//! Measured-boot-compliant rc-stage GPU trial latch (`docs/spec/conditor.md`
//! §4.3, `docs/spec/tpm-boot.md` §5.3).
//!
//! Because Atrium's signed `BootManifest` forbids unsigned `nextboot_enable`,
//! `nextboot_conf`, `module_blacklist`, and `*_load` overrides in `loader.conf`,
//! `atrium_bootfb.ko` is always preloaded and native GPU promotion happens at
//! rc-stage behind a durable state file (`/var/db/atrium/gpu-trial.state`,
//! mode `0600`, root-owned directory).
//!
//! State machine:
//! - `Armed { driver }` -> atomically persisted to `Pending { driver }` BEFORE
//!   `kldload` -> returns `GpuBootDecision::LoadTrial { driver }`.
//! - `Pending { driver }` -> previous trial crashed/hung/timed out before
//!   confirmation -> atomically persisted to `Reverted { driver, reason }` ->
//!   returns `GpuBootDecision::FallbackSafeGraphics { reverted_driver }`.
//! - `Confirmed { driver }` -> returns `GpuBootDecision::LoadConfirmed { driver }`.
//! - `Idle` | `Reverted` | missing | corrupt | oversized -> fails closed to
//!   `GpuBootDecision::UseSafeGraphics`.

use core::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::recovery::fill_random;

/// Root-owned directory containing the GPU trial latch file.
pub const DEFAULT_STATE_DIR: &str = "/var/db/atrium";
/// Default path to the durable GPU trial latch file (`0600 root:wheel`).
pub const DEFAULT_STATE_PATH: &str = "/var/db/atrium/gpu-trial.state";
/// Maximum accepted size of `gpu-trial.state` in bytes (`4 KiB`).
pub const MAX_STATE_FILE_BYTES: usize = 4096;
/// Maximum validated driver token length (`^[a-z0-9_]{1,64}$`).
pub const MAX_DRIVER_LEN: usize = 64;
/// Maximum validated revert reason length in bytes.
pub const MAX_REASON_LEN: usize = 256;
/// Default duration of the trusted first-boot GPU confirmation sheet.
pub const CONFIRM_TIMEOUT_SECS: u64 = 15;
/// Canonical reason recorded when a boot observes an unconfirmed `Pending` trial.
pub const PREVIOUS_TRIAL_UNCONFIRMED_REASON: &str = "previous trial did not confirm";

const SCHEMA_VERSION: u32 = 1;

/// Durable state persisted in `/var/db/atrium/gpu-trial.state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuTrialState {
    Idle,
    Armed { driver: String },
    Pending { driver: String },
    Confirmed { driver: String },
    Reverted { driver: String, reason: String },
}

/// Decision returned to the rc-stage GPU loader (`etc/rc.d/atrium_gpu_trial`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuBootDecision {
    /// Transitioned `Armed -> Pending` durably on disk; load native GPU kmod for trial.
    LoadTrial { driver: String },
    /// Observed unconfirmed `Pending` from a crashed/hung/timed-out trial;
    /// transitioned `Pending -> Reverted` and fall back to `atrium_bootfb` with notice.
    FallbackSafeGraphics { reverted_driver: String },
    /// Driver was previously confirmed by the user; load native GPU kmod normally.
    LoadConfirmed { driver: String },
    /// Stay on safe graphics (`atrium_bootfb`).
    UseSafeGraphics,
}

/// Errors returned by strict state parsing, validation, or durable persistence.
#[derive(Debug)]
pub enum GpuTrialError {
    Io(io::Error),
    Oversized,
    InvalidDriver(String),
    InvalidReason(String),
    Parse(String),
    InvalidTransition { from: &'static str, action: &'static str },
}

impl fmt::Display for GpuTrialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GpuTrialError::Io(e) => write!(f, "gpu-trial I/O error: {e}"),
            GpuTrialError::Oversized => write!(f, "gpu-trial.state exceeds {MAX_STATE_FILE_BYTES} bytes"),
            GpuTrialError::InvalidDriver(d) => write!(f, "invalid GPU driver token: {d:?}"),
            GpuTrialError::InvalidReason(r) => write!(f, "invalid revert reason: {r:?}"),
            GpuTrialError::Parse(msg) => write!(f, "malformed gpu-trial.state: {msg}"),
            GpuTrialError::InvalidTransition { from, action } => {
                write!(f, "cannot {action} GPU trial from state {from}")
            }
        }
    }
}

impl std::error::Error for GpuTrialError {}

impl From<io::Error> for GpuTrialError {
    fn from(e: io::Error) -> Self {
        GpuTrialError::Io(e)
    }
}

impl GpuTrialState {
    fn kind_name(&self) -> &'static str {
        match self {
            GpuTrialState::Idle => "idle",
            GpuTrialState::Armed { .. } => "armed",
            GpuTrialState::Pending { .. } => "pending",
            GpuTrialState::Confirmed { .. } => "confirmed",
            GpuTrialState::Reverted { .. } => "reverted",
        }
    }
}

pub(crate) fn valid_driver_token_bytes(b: &[u8]) -> bool {
    !b.is_empty()
        && b.len() <= MAX_DRIVER_LEN
        && b.iter()
            .all(|&c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'_'))
}

pub(crate) fn valid_reason_bytes(b: &[u8]) -> bool {
    !b.is_empty()
        && b.len() <= MAX_REASON_LEN
        && b.iter()
            .all(|&c| (0x20..=0x7e).contains(&c) && c != b'"' && c != b'\\')
}

/// Validate a GPU kmod driver token against `^[a-z0-9_]{1,64}$`.
pub fn is_valid_driver_token(driver: &str) -> bool {
    valid_driver_token_bytes(driver.as_bytes())
}

/// Validate a single-line revert reason: 1..=256 printable ASCII bytes without
/// quotes or backslashes (refuses injection rather than escaping).
pub fn is_valid_reason(reason: &str) -> bool {
    valid_reason_bytes(reason.as_bytes())
}

/// Render a [`GpuTrialState`] to canonical key-value text, refusing any invalid
/// token rather than escaping.
pub fn format_state(state: &GpuTrialState) -> Result<String, GpuTrialError> {
    match state {
        GpuTrialState::Idle => Ok(format!("schema = {SCHEMA_VERSION}\nstate = \"idle\"\n")),
        GpuTrialState::Armed { driver } => {
            if !is_valid_driver_token(driver) {
                return Err(GpuTrialError::InvalidDriver(driver.clone()));
            }
            Ok(format!(
                "schema = {SCHEMA_VERSION}\nstate = \"armed\"\ndriver = \"{driver}\"\n"
            ))
        }
        GpuTrialState::Pending { driver } => {
            if !is_valid_driver_token(driver) {
                return Err(GpuTrialError::InvalidDriver(driver.clone()));
            }
            Ok(format!(
                "schema = {SCHEMA_VERSION}\nstate = \"pending\"\ndriver = \"{driver}\"\n"
            ))
        }
        GpuTrialState::Confirmed { driver } => {
            if !is_valid_driver_token(driver) {
                return Err(GpuTrialError::InvalidDriver(driver.clone()));
            }
            Ok(format!(
                "schema = {SCHEMA_VERSION}\nstate = \"confirmed\"\ndriver = \"{driver}\"\n"
            ))
        }
        GpuTrialState::Reverted { driver, reason } => {
            if !is_valid_driver_token(driver) {
                return Err(GpuTrialError::InvalidDriver(driver.clone()));
            }
            if !is_valid_reason(reason) {
                return Err(GpuTrialError::InvalidReason(reason.clone()));
            }
            Ok(format!(
                "schema = {SCHEMA_VERSION}\nstate = \"reverted\"\ndriver = \"{driver}\"\nreason = \"{reason}\"\n"
            ))
        }
    }
}

fn parse_quoted_value<'a>(raw: &'a str, key: &str) -> Result<&'a str, GpuTrialError> {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| GpuTrialError::Parse(format!("{key} must be a quoted string")))?;
    if inner.bytes().any(|b| b == b'"' || b == b'\\') {
        return Err(GpuTrialError::Parse(format!(
            "{key} contains forbidden quote or backslash"
        )));
    }
    Ok(inner)
}

/// Strictly parse bounded `gpu-trial.state` bytes (`<= 4 KiB`). Rejects unknown
/// keys, duplicate keys, unsupported schemas, and unvalidated tokens.
pub fn parse_state(bytes: &[u8]) -> Result<GpuTrialState, GpuTrialError> {
    if bytes.len() > MAX_STATE_FILE_BYTES {
        return Err(GpuTrialError::Oversized);
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| GpuTrialError::Parse("state file is not valid UTF-8".into()))?;

    let mut schema: Option<u32> = None;
    let mut state: Option<&str> = None;
    let mut driver: Option<&str> = None;
    let mut reason: Option<&str> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(GpuTrialError::Parse("expected key = value line".into()));
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "schema" => {
                if schema.is_some() {
                    return Err(GpuTrialError::Parse("duplicate schema key".into()));
                }
                let parsed: u32 = val
                    .parse()
                    .map_err(|_| GpuTrialError::Parse("invalid schema integer".into()))?;
                if parsed != SCHEMA_VERSION {
                    return Err(GpuTrialError::Parse(format!(
                        "unsupported schema version {parsed}"
                    )));
                }
                schema = Some(parsed);
            }
            "state" => {
                if state.is_some() {
                    return Err(GpuTrialError::Parse("duplicate state key".into()));
                }
                state = Some(parse_quoted_value(val, "state")?);
            }
            "driver" => {
                if driver.is_some() {
                    return Err(GpuTrialError::Parse("duplicate driver key".into()));
                }
                let tok = parse_quoted_value(val, "driver")?;
                if !is_valid_driver_token(tok) {
                    return Err(GpuTrialError::InvalidDriver(tok.into()));
                }
                driver = Some(tok);
            }
            "reason" => {
                if reason.is_some() {
                    return Err(GpuTrialError::Parse("duplicate reason key".into()));
                }
                let txt = parse_quoted_value(val, "reason")?;
                if !is_valid_reason(txt) {
                    return Err(GpuTrialError::InvalidReason(txt.into()));
                }
                reason = Some(txt);
            }
            other => {
                return Err(GpuTrialError::Parse(format!("unknown key {other:?}")));
            }
        }
    }

    if schema != Some(SCHEMA_VERSION) {
        return Err(GpuTrialError::Parse("missing schema = 1".into()));
    }
    let state = state.ok_or_else(|| GpuTrialError::Parse("missing state".into()))?;

    match state {
        "idle" => {
            if driver.is_some() || reason.is_some() {
                return Err(GpuTrialError::Parse(
                    "idle state must not set driver or reason".into(),
                ));
            }
            Ok(GpuTrialState::Idle)
        }
        "armed" => {
            if reason.is_some() {
                return Err(GpuTrialError::Parse("armed state must not set reason".into()));
            }
            let d = driver.ok_or_else(|| GpuTrialError::Parse("armed state missing driver".into()))?;
            Ok(GpuTrialState::Armed { driver: d.into() })
        }
        "pending" => {
            if reason.is_some() {
                return Err(GpuTrialError::Parse("pending state must not set reason".into()));
            }
            let d =
                driver.ok_or_else(|| GpuTrialError::Parse("pending state missing driver".into()))?;
            Ok(GpuTrialState::Pending { driver: d.into() })
        }
        "confirmed" => {
            if reason.is_some() {
                return Err(GpuTrialError::Parse(
                    "confirmed state must not set reason".into(),
                ));
            }
            let d = driver
                .ok_or_else(|| GpuTrialError::Parse("confirmed state missing driver".into()))?;
            Ok(GpuTrialState::Confirmed { driver: d.into() })
        }
        "reverted" => {
            let d = driver
                .ok_or_else(|| GpuTrialError::Parse("reverted state missing driver".into()))?;
            let r = reason
                .ok_or_else(|| GpuTrialError::Parse("reverted state missing reason".into()))?;
            Ok(GpuTrialState::Reverted {
                driver: d.into(),
                reason: r.into(),
            })
        }
        other => Err(GpuTrialError::Parse(format!("unknown state {other:?}"))),
    }
}

/// Pure rc-stage boot transition: given the parsed [`GpuTrialState`], returns
/// `(decision, next_state_to_persist_before_acting)`.
///
/// Any unvalidated driver token fails closed to `UseSafeGraphics`.
pub fn plan_gpu_boot(state: &GpuTrialState) -> (GpuBootDecision, Option<GpuTrialState>) {
    match state {
        GpuTrialState::Armed { driver } => {
            if !is_valid_driver_token(driver) {
                return (GpuBootDecision::UseSafeGraphics, None);
            }
            (
                GpuBootDecision::LoadTrial {
                    driver: driver.clone(),
                },
                Some(GpuTrialState::Pending {
                    driver: driver.clone(),
                }),
            )
        }
        GpuTrialState::Pending { driver } => {
            if !is_valid_driver_token(driver) {
                return (GpuBootDecision::UseSafeGraphics, None);
            }
            (
                GpuBootDecision::FallbackSafeGraphics {
                    reverted_driver: driver.clone(),
                },
                Some(GpuTrialState::Reverted {
                    driver: driver.clone(),
                    reason: PREVIOUS_TRIAL_UNCONFIRMED_REASON.into(),
                }),
            )
        }
        GpuTrialState::Confirmed { driver } => {
            if !is_valid_driver_token(driver) {
                return (GpuBootDecision::UseSafeGraphics, None);
            }
            (
                GpuBootDecision::LoadConfirmed {
                    driver: driver.clone(),
                },
                None,
            )
        }
        GpuTrialState::Idle | GpuTrialState::Reverted { .. } => {
            (GpuBootDecision::UseSafeGraphics, None)
        }
    }
}

/// Durable file-backed GPU trial latch stored at `/var/db/atrium/gpu-trial.state`
/// (or a custom path in tests).
#[derive(Debug, Clone)]
pub struct GpuTrialLatch {
    path: PathBuf,
}

impl Default for GpuTrialLatch {
    fn default() -> Self {
        Self::new(DEFAULT_STATE_PATH)
    }
}

impl GpuTrialLatch {
    /// Create a latch bound to `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The latch state file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Strictly read and parse the state file (`O_NOFOLLOW`, `<= 4 KiB`).
    pub fn read(&self) -> Result<GpuTrialState, GpuTrialError> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)?;
        let meta = f.metadata()?;
        if !meta.is_file() {
            return Err(GpuTrialError::Parse("state path is not a regular file".into()));
        }
        if meta.len() > MAX_STATE_FILE_BYTES as u64 {
            return Err(GpuTrialError::Oversized);
        }
        let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_STATE_FILE_BYTES));
        f.take(MAX_STATE_FILE_BYTES as u64 + 1).read_to_end(&mut buf)?;
        if buf.len() > MAX_STATE_FILE_BYTES {
            return Err(GpuTrialError::Oversized);
        }
        parse_state(&buf)
    }

    /// Atomically persist `state` as mode `0600` (`O_EXCL` fresh temp file +
    /// `fchmod` 0600 + `fsync` + `rename` + `fsync` parent dir).
    pub fn write(&self, state: &GpuTrialState) -> Result<(), GpuTrialError> {
        let body = format_state(state)?;
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "state path has no parent directory")
            })?;

        let mut rand_bytes = [0u8; 8];
        fill_random(&mut rand_bytes)
            .map_err(|e| io::Error::other(format!("random temp name: {e}")))?;
        let mut hex_nonce = String::with_capacity(16);
        for b in rand_bytes {
            hex_nonce.push_str(&format!("{b:02x}"));
        }
        let tmp_name = format!(".gpu-trial.state.tmp.{}.{}", std::process::id(), hex_nonce);
        let tmp_path = parent.join(tmp_name);

        let write_result = (|| -> io::Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp_path)?;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp_path, &self.path)?;
            Ok(())
        })();

        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(GpuTrialError::Io(e));
        }

        // Durability: fsync parent directory so the rename survives power loss.
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Arm a native GPU driver for trial on the next boot (`state = "armed"`).
    pub fn arm_trial(&self, driver: &str) -> Result<(), GpuTrialError> {
        if !is_valid_driver_token(driver) {
            return Err(GpuTrialError::InvalidDriver(driver.into()));
        }
        self.write(&GpuTrialState::Armed {
            driver: driver.into(),
        })
    }

    /// Execute the rc-stage boot latch transition (`docs/spec/conditor.md` §4.3):
    ///
    /// - `Armed { driver }` -> atomically writes `Pending { driver }` BEFORE
    ///   returning `LoadTrial { driver }`. If persisting `Pending` fails, fails
    ///   closed to `UseSafeGraphics` so a crash can never loop.
    /// - `Pending { driver }` -> atomically writes `Reverted { driver, reason:
    ///   "previous trial did not confirm" }` and returns
    ///   `FallbackSafeGraphics { reverted_driver }`.
    /// - `Confirmed { driver }` -> returns `LoadConfirmed { driver }`.
    /// - `Idle` | `Reverted` | missing | corrupt | oversized -> fails closed to
    ///   `UseSafeGraphics`.
    pub fn decide_gpu_boot(&self) -> GpuBootDecision {
        let state = match self.read() {
            Ok(s) => s,
            Err(_) => return GpuBootDecision::UseSafeGraphics,
        };
        let (decision, next_state) = plan_gpu_boot(&state);
        if let Some(next) = next_state {
            if let Err(_e) = self.write(&next) {
                return match decision {
                    // Never load an unlatched trial driver if Pending wasn't committed.
                    GpuBootDecision::LoadTrial { .. } => GpuBootDecision::UseSafeGraphics,
                    // Already falling back to safe graphics.
                    other => other,
                };
            }
        }
        decision
    }

    /// Confirm an active `Pending` GPU trial (`Pending -> Confirmed`), called
    /// when the user clicks "Keep Accelerated Graphics" on the 15 s trusted sheet.
    pub fn confirm_trial(&self) -> Result<GpuTrialState, GpuTrialError> {
        let current = self.read()?;
        match current {
            GpuTrialState::Pending { driver } => {
                let confirmed = GpuTrialState::Confirmed { driver };
                self.write(&confirmed)?;
                Ok(confirmed)
            }
            other => Err(GpuTrialError::InvalidTransition {
                from: other.kind_name(),
                action: "confirm",
            }),
        }
    }

    /// Revert an active GPU trial (`Pending`/`Armed`/`Confirmed` -> `Reverted`),
    /// called when the user clicks "Revert to Safe Graphics" or when the 15 s
    /// confirmation countdown expires.
    pub fn revert_trial(&self, reason: &str) -> Result<GpuTrialState, GpuTrialError> {
        if !is_valid_reason(reason) {
            return Err(GpuTrialError::InvalidReason(reason.into()));
        }
        let current = self.read()?;
        let driver = match current {
            GpuTrialState::Pending { driver }
            | GpuTrialState::Armed { driver }
            | GpuTrialState::Confirmed { driver } => driver,
            other => {
                return Err(GpuTrialError::InvalidTransition {
                    from: other.kind_name(),
                    action: "revert",
                });
            }
        };
        let reverted = GpuTrialState::Reverted {
            driver,
            reason: reason.into(),
        };
        self.write(&reverted)?;
        Ok(reverted)
    }
}

/// Execute the rc-stage boot decision on `latch` (convenience free function).
pub fn decide_gpu_boot(latch: &GpuTrialLatch) -> GpuBootDecision {
    latch.decide_gpu_boot()
}

/// Confirm the active GPU trial at [`DEFAULT_STATE_PATH`].
pub fn confirm_trial() -> Result<GpuTrialState, GpuTrialError> {
    GpuTrialLatch::default().confirm_trial()
}

/// Revert the active GPU trial at [`DEFAULT_STATE_PATH`].
pub fn revert_trial(reason: &str) -> Result<GpuTrialState, GpuTrialError> {
    GpuTrialLatch::default().revert_trial(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_latch(tag: &str) -> (PathBuf, GpuTrialLatch) {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ostiarius-gpu-trial-{}-{}-{seq}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gpu-trial.state");
        (dir, GpuTrialLatch::new(path))
    }

    #[test]
    fn full_happy_lifecycle_armed_pending_confirmed() {
        let (dir, latch) = temp_latch("happy");

        // Missing state file fails closed to safe graphics.
        assert_eq!(decide_gpu_boot(&latch), GpuBootDecision::UseSafeGraphics);

        // Installer arms atrium_gpu_amd.
        latch.arm_trial("atrium_gpu_amd").unwrap();
        assert_eq!(
            latch.read().unwrap(),
            GpuTrialState::Armed {
                driver: "atrium_gpu_amd".into()
            }
        );
        // Verify atomic write created 0600 permissions.
        let mode = std::fs::metadata(latch.path()).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "gpu-trial.state must be mode 0600");

        // First boot transitions Armed -> Pending atomically BEFORE kldload.
        assert_eq!(
            decide_gpu_boot(&latch),
            GpuBootDecision::LoadTrial {
                driver: "atrium_gpu_amd".into()
            }
        );
        assert_eq!(
            latch.read().unwrap(),
            GpuTrialState::Pending {
                driver: "atrium_gpu_amd".into()
            }
        );

        // User clicks "Keep Accelerated Graphics" on 15 s trusted sheet.
        let confirmed = latch.confirm_trial().unwrap();
        assert_eq!(
            confirmed,
            GpuTrialState::Confirmed {
                driver: "atrium_gpu_amd".into()
            }
        );
        assert_eq!(latch.read().unwrap(), confirmed);

        // Subsequent boots stay Confirmed and load native driver.
        assert_eq!(
            decide_gpu_boot(&latch),
            GpuBootDecision::LoadConfirmed {
                driver: "atrium_gpu_amd".into()
            }
        );
        assert_eq!(latch.read().unwrap(), confirmed);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_simulation_armed_pending_reboot_without_confirm_reverts_to_safe_graphics() {
        let (dir, latch) = temp_latch("crash");

        latch.arm_trial("atrium_gpu_amd").unwrap();
        assert_eq!(
            decide_gpu_boot(&latch),
            GpuBootDecision::LoadTrial {
                driver: "atrium_gpu_amd".into()
            }
        );
        // Simulate kernel panic / hang / power cycle before confirmation: state remains Pending.
        assert_eq!(
            latch.read().unwrap(),
            GpuTrialState::Pending {
                driver: "atrium_gpu_amd".into()
            }
        );

        // Next boot detects unconfirmed Pending -> atomically writes Reverted + FallbackSafeGraphics.
        assert_eq!(
            decide_gpu_boot(&latch),
            GpuBootDecision::FallbackSafeGraphics {
                reverted_driver: "atrium_gpu_amd".into()
            }
        );
        assert_eq!(
            latch.read().unwrap(),
            GpuTrialState::Reverted {
                driver: "atrium_gpu_amd".into(),
                reason: PREVIOUS_TRIAL_UNCONFIRMED_REASON.into(),
            }
        );

        // Subsequent boot stays cleanly on safe graphics without looping.
        assert_eq!(decide_gpu_boot(&latch), GpuBootDecision::UseSafeGraphics);

        // Cannot confirm a reverted trial.
        assert!(matches!(
            latch.confirm_trial(),
            Err(GpuTrialError::InvalidTransition {
                from: "reverted",
                action: "confirm"
            })
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_revert_from_sheet_or_timeout_persists_reason() {
        let (dir, latch) = temp_latch("revert");

        latch.arm_trial("atrium_virtio_gpu").unwrap();
        assert_eq!(
            decide_gpu_boot(&latch),
            GpuBootDecision::LoadTrial {
                driver: "atrium_virtio_gpu".into()
            }
        );

        let reverted = latch.revert_trial("15s confirmation timeout").unwrap();
        assert_eq!(
            reverted,
            GpuTrialState::Reverted {
                driver: "atrium_virtio_gpu".into(),
                reason: "15s confirmation timeout".into(),
            }
        );
        assert_eq!(decide_gpu_boot(&latch), GpuBootDecision::UseSafeGraphics);

        // Re-arming later (e.g. from Curia after a driver update) works cleanly.
        latch.arm_trial("atrium_virtio_gpu").unwrap();
        assert_eq!(
            decide_gpu_boot(&latch),
            GpuBootDecision::LoadTrial {
                driver: "atrium_virtio_gpu".into()
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_and_corrupt_and_oversized_and_symlink_fail_closed() {
        let (dir, latch) = temp_latch("failclosed");

        // Idle -> UseSafeGraphics; cannot confirm or revert Idle.
        latch.write(&GpuTrialState::Idle).unwrap();
        assert_eq!(decide_gpu_boot(&latch), GpuBootDecision::UseSafeGraphics);
        assert!(matches!(
            latch.confirm_trial(),
            Err(GpuTrialError::InvalidTransition { from: "idle", .. })
        ));
        assert!(matches!(
            latch.revert_trial("test"),
            Err(GpuTrialError::InvalidTransition { from: "idle", .. })
        ));

        // Corrupt / unknown / malformed files all fail closed to UseSafeGraphics.
        let bad_payloads: &[&[u8]] = &[
            b"",
            b"not valid toml",
            b"schema = 2\nstate = \"armed\"\ndriver = \"atrium_gpu_amd\"\n",
            b"schema = 1\nstate = \"unknown\"\ndriver = \"atrium_gpu_amd\"\n",
            b"schema = 1\nstate = \"armed\"\n",
            b"schema = 1\nstate = \"armed\"\ndriver = \"../evil\"\n",
            b"schema = 1\nstate = \"confirmed\"\ndriver = \"atrium_gpu_amd\"\nextra = \"x\"\n",
            b"schema = 1\nstate = \"reverted\"\ndriver = \"atrium_gpu_amd\"\n",
            b"schema = 1\nstate = \"idle\"\ndriver = \"atrium_gpu_amd\"\n",
            b"schema = 1\nstate = \"armed\"\nstate = \"armed\"\ndriver = \"atrium_gpu_amd\"\n",
            &[0xff, 0xfe, 0x00],
        ];
        for payload in bad_payloads {
            std::fs::write(latch.path(), payload).unwrap();
            assert!(latch.read().is_err(), "corrupt payload should fail parse");
            assert_eq!(
                decide_gpu_boot(&latch),
                GpuBootDecision::UseSafeGraphics,
                "corrupt payload must fail closed"
            );
        }

        // Oversized (> 4 KiB) fails closed.
        let oversized = format!(
            "schema = 1\nstate = \"armed\"\ndriver = \"atrium_gpu_amd\"\n#{}\n",
            "x".repeat(MAX_STATE_FILE_BYTES + 32)
        );
        std::fs::write(latch.path(), oversized.as_bytes()).unwrap();
        assert!(matches!(latch.read(), Err(GpuTrialError::Oversized)));
        assert_eq!(decide_gpu_boot(&latch), GpuBootDecision::UseSafeGraphics);

        // Symlink at state path is rejected (O_NOFOLLOW) and fails closed.
        let target = dir.join("real-target");
        std::fs::write(
            &target,
            "schema = 1\nstate = \"confirmed\"\ndriver = \"atrium_gpu_amd\"\n",
        )
        .unwrap();
        let _ = std::fs::remove_file(latch.path());
        std::os::unix::fs::symlink(&target, latch.path()).unwrap();
        assert!(latch.read().is_err());
        assert_eq!(decide_gpu_boot(&latch), GpuBootDecision::UseSafeGraphics);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_driver_tokens_and_injection_reasons_are_rejected() {
        let (dir, latch) = temp_latch("tokens");

        let bad_drivers = [
            "",
            "Atrium_Gpu",          // uppercase
            "atrium-gpu-amd",      // hyphens disallowed by ^[a-z0-9_]{1,64}$
            "../atrium_gpu_amd",   // path traversal
            "atrium_gpu_amd;id",   // shell metachar
            "atrium_gpu_amd\nevil",// newline injection
            "atrium gpu",          // space
            &"a".repeat(65),       // > 64 chars
        ];
        for bad in bad_drivers {
            assert!(!is_valid_driver_token(bad), "driver {bad:?} must be rejected");
            assert!(matches!(
                latch.arm_trial(bad),
                Err(GpuTrialError::InvalidDriver(_))
            ));
            // Pure planner also fails closed on hand-constructed invalid tokens.
            let (dec, next) = plan_gpu_boot(&GpuTrialState::Armed { driver: bad.into() });
            assert_eq!(dec, GpuBootDecision::UseSafeGraphics);
            assert_eq!(next, None);
        }

        // Valid 64-char boundary token succeeds.
        let max_driver = "a".repeat(64);
        assert!(is_valid_driver_token(&max_driver));
        latch.arm_trial(&max_driver).unwrap();
        assert_eq!(
            decide_gpu_boot(&latch),
            GpuBootDecision::LoadTrial { driver: max_driver }
        );

        // Reason validation refuses empty, control chars, quotes, backslashes, > 256 B.
        let bad_reasons = [
            "",
            "line1\nstate = \"confirmed\"",
            "quote \" inside",
            "backslash \\ inside",
            "tab\there",
            &"r".repeat(MAX_REASON_LEN + 1),
        ];
        for bad in bad_reasons {
            assert!(!is_valid_reason(bad), "reason {bad:?} must be rejected");
            assert!(matches!(
                latch.revert_trial(bad),
                Err(GpuTrialError::InvalidReason(_))
            ));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_temp_files_left_behind_after_atomic_writes() {
        let (dir, latch) = temp_latch("atomic");
        latch.arm_trial("atrium_gpu_amd").unwrap();
        decide_gpu_boot(&latch);
        latch.confirm_trial().unwrap();

        let entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["gpu-trial.state".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn armed_fails_closed_if_pending_cannot_be_persisted() {
        let (dir, latch) = temp_latch("ro-failclosed");
        latch.arm_trial("atrium_gpu_amd").unwrap();

        // SAFETY: geteuid has no preconditions.
        let is_root = unsafe { libc::geteuid() } == 0;
        if !is_root {
            // Make parent directory read-only so writing Pending fails.
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            assert_eq!(
                decide_gpu_boot(&latch),
                GpuBootDecision::UseSafeGraphics,
                "must not load trial driver if Pending transition could not be committed"
            );
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
