//! Graphics Driver status & GPU trial re-arm model and view
//! (`docs/spec/conditor.md` §4.2–§4.3).
//!
//! Rendered on Curia's Devices page directly below the Secure Boot card.
//! Reads `/etc/atrium/hardware.toml` and `/var/db/atrium/gpu-trial.state` with
//! strict bounded readers (`<= 16 KiB`) and strict driver token validation
//! (`^[a-z0-9_]{1,32}$`), failing closed on oversized files or invalid tokens.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use pergola::theme::{type_size, Weight};
use pergola::view::Ctx;
use pergola::widgets::phosphor as ph;
use pergola::Mutable;

use crate::secure_boot::{with_sb, SecureBootSection};
use crate::view::{button, card, em, icon, text, width, CuriaView, Look};

/// Default hardware profile written by `conditord` (`conditor.md` §4.2).
pub const DEFAULT_HARDWARE_TOML_PATH: &str = "/etc/atrium/hardware.toml";
/// Default durable GPU trial latch path (`conditor.md` §4.3).
pub const DEFAULT_GPU_TRIAL_STATE_PATH: &str = "/var/db/atrium/gpu-trial.state";
/// Default privileged helper binary invoked to arm the next-boot GPU trial.
pub const DEFAULT_GPU_TRIAL_ARM_BIN: &str = "/usr/local/bin/atrium-oobe";
/// Hard upper bound on config and latch files (`16 KiB`).
pub const MAX_CONFIG_FILE_BYTES: usize = 16 * 1024;
/// Maximum validated driver token length (`^[a-z0-9_]{1,32}$`).
pub const MAX_DRIVER_LEN: usize = 32;
/// Maximum validated PCI location length.
pub const MAX_PCI_LOC_LEN: usize = 64;
/// Maximum validated revert reason length.
pub const MAX_REASON_LEN: usize = 256;

/// Validate a GPU driver token strictly against `^[a-z0-9_]{1,32}$`.
pub fn is_valid_driver_token(tok: &str) -> bool {
    !tok.is_empty()
        && tok.len() <= MAX_DRIVER_LEN
        && tok
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
}

/// Validate a PCI location token (e.g. `pci0:3:0:0`).
pub fn is_valid_pci_loc(tok: &str) -> bool {
    !tok.is_empty()
        && tok.len() <= MAX_PCI_LOC_LEN
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'))
}

/// Validate a single-line revert reason (printable ASCII without quotes/backslash).
pub fn is_valid_reason(reason: &str) -> bool {
    !reason.is_empty()
        && reason.len() <= MAX_REASON_LEN
        && reason
            .bytes()
            .all(|b| (0x20..=0x7e).contains(&b) && b != b'"' && b != b'\\')
}

/// Parsed `[display]` section of `/etc/atrium/hardware.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwareDisplayProfile {
    pub safe_driver: String,
    pub native_driver: String,
    pub gpu_pci_loc: Option<String>,
    pub trial_eligible: bool,
}

/// Latch state persisted in `/var/db/atrium/gpu-trial.state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialLatchState {
    Idle,
    Armed,
    Pending,
    Confirmed,
    Reverted,
}

/// Parsed `/var/db/atrium/gpu-trial.state`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuTrialLatchInfo {
    pub state: TrialLatchState,
    pub driver: Option<String>,
    pub attempts: Option<u32>,
    pub reason: Option<String>,
}

/// Combined hardware profile + trial latch state rendered on Devices page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuTrialStatus {
    pub hardware: HardwareDisplayProfile,
    pub latch: Option<GpuTrialLatchInfo>,
}

impl GpuTrialStatus {
    /// Whether the UI should offer `"Retry Accelerated Graphics…"`:
    /// `trial_eligible && native_driver != "none"` and latch state is `Reverted`.
    pub fn can_retry(&self) -> bool {
        self.hardware.trial_eligible
            && self.hardware.native_driver != "none"
            && matches!(
                self.latch.as_ref().map(|l| l.state),
                Some(TrialLatchState::Reverted)
            )
    }
}

/// Interactive confirmation phase for re-arming a reverted GPU trial.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum TrialArmPhase {
    #[default]
    Idle,
    Confirming,
    Arming,
    Done(Result<String, String>),
}

/// Side-effect intents emitted by [`GpuTrialSection`] to `main.rs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    Refresh,
    ArmTrial { driver: String },
}

/// Pure model for the Graphics Driver card on Curia's Devices page.
#[derive(Clone, Debug, Default)]
pub struct GpuTrialSection {
    pub status: Option<Result<GpuTrialStatus, String>>,
    pub phase: TrialArmPhase,
    pub wants: Vec<Want>,
}

impl GpuTrialSection {
    pub fn new() -> Self {
        Self {
            status: None,
            phase: TrialArmPhase::Idle,
            wants: vec![Want::Refresh],
        }
    }

    pub fn refresh(&mut self) {
        self.wants.push(Want::Refresh);
    }

    pub fn take_wants(&mut self) -> Vec<Want> {
        std::mem::take(&mut self.wants)
    }

    pub fn apply_status(&mut self, res: Result<GpuTrialStatus, String>) {
        if matches!(self.phase, TrialArmPhase::Confirming) {
            let still_eligible = matches!(&res, Ok(st) if st.can_retry());
            if !still_eligible {
                self.phase = TrialArmPhase::Idle;
            }
        }
        self.status = Some(res);
    }

    /// Open inline confirmation when `can_retry()` holds. Never emits `Want::ArmTrial` directly.
    pub fn begin_confirm(&mut self) {
        if matches!(self.phase, TrialArmPhase::Arming) {
            return;
        }
        let Some(Ok(st)) = &self.status else {
            self.phase = TrialArmPhase::Done(Err(
                "Graphics driver status is not available yet; cannot arm GPU trial.".into(),
            ));
            return;
        };
        if !st.can_retry() {
            self.phase = TrialArmPhase::Done(Err(
                "GPU trial retry is only available after a reverted trial on eligible hardware."
                    .into(),
            ));
            return;
        }
        self.phase = TrialArmPhase::Confirming;
    }

    pub fn cancel(&mut self) {
        if !matches!(self.phase, TrialArmPhase::Arming) {
            self.phase = TrialArmPhase::Idle;
        }
    }

    /// Confirm arming the GPU trial for the next boot, emitting [`Want::ArmTrial`].
    pub fn confirm_arm(&mut self) -> bool {
        if !matches!(self.phase, TrialArmPhase::Confirming) {
            return false;
        }
        let Some(Ok(st)) = &self.status else {
            self.phase = TrialArmPhase::Idle;
            return false;
        };
        if !st.can_retry()
            || !is_valid_driver_token(&st.hardware.native_driver)
            || st.hardware.native_driver == "none"
        {
            self.phase = TrialArmPhase::Done(Err(
                "Graphics driver is not eligible for a GPU trial.".into(),
            ));
            return false;
        }
        self.phase = TrialArmPhase::Arming;
        self.wants.push(Want::ArmTrial {
            driver: st.hardware.native_driver.clone(),
        });
        true
    }

    pub fn apply_arm_result(&mut self, res: Result<String, String>) {
        self.phase = TrialArmPhase::Done(res);
        self.wants.push(Want::Refresh);
    }

    pub fn summary_lines(&self) -> (String, String, Option<String>) {
        match &self.status {
            None => (
                "Checking graphics driver state…".into(),
                "Reading hardware profile and GPU trial latch".into(),
                None,
            ),
            Some(Err(e)) => (
                "Graphics driver status unavailable".into(),
                e.clone(),
                None,
            ),
            Some(Ok(st)) => {
                let hw = &st.hardware;
                let latch_state = st.latch.as_ref().map(|l| l.state);
                let latch_drv = st
                    .latch
                    .as_ref()
                    .and_then(|l| l.driver.as_deref())
                    .unwrap_or(&hw.native_driver);

                let head = match latch_state {
                    Some(TrialLatchState::Confirmed) => {
                        format!("Accelerated graphics active ({latch_drv})")
                    }
                    Some(TrialLatchState::Armed) => {
                        format!("GPU trial armed for next boot ({latch_drv})")
                    }
                    Some(TrialLatchState::Pending) => {
                        format!("GPU trial pending confirmation ({latch_drv})")
                    }
                    Some(TrialLatchState::Reverted) => {
                        format!("Safe Graphics active ({}) — trial reverted", hw.safe_driver)
                    }
                    Some(TrialLatchState::Idle) | None => {
                        format!("Safe Graphics active ({})", hw.safe_driver)
                    }
                };

                let mut sub = if hw.native_driver == "none" {
                    "Native driver: none · Safe fallback only".to_string()
                } else if hw.trial_eligible {
                    format!("Native driver: {} · Trial eligible", hw.native_driver)
                } else {
                    format!("Native driver: {} · Trial disabled", hw.native_driver)
                };
                if let Some(pci) = &hw.gpu_pci_loc {
                    sub.push_str(&format!(" · PCI: {pci}"));
                }
                if let Some(attempts) = st.latch.as_ref().and_then(|l| l.attempts) {
                    sub.push_str(&format!(" · Attempts: {attempts}"));
                }

                let guidance = match latch_state {
                    Some(TrialLatchState::Reverted) => {
                        let reason = st
                            .latch
                            .as_ref()
                            .and_then(|l| l.reason.as_deref());
                        let mut msg = match reason {
                            Some(r) => format!("Previous {latch_drv} trial reverted ({r})."),
                            None => format!("Previous {latch_drv} trial reverted."),
                        };
                        if st.can_retry() {
                            msg.push_str(" Retry arms the next boot for a 15 s display check.");
                        }
                        Some(msg)
                    }
                    Some(TrialLatchState::Armed) => Some(
                        "Restart to test accelerated graphics with automatic Safe Graphics rollback."
                            .to_string(),
                    ),
                    _ if !hw.trial_eligible && hw.native_driver != "none" => Some(
                        "Automatic GPU trial is disabled for this adapter; Safe Graphics remains active."
                            .to_string(),
                    ),
                    _ => None,
                };

                (head, sub, guidance)
            }
        }
    }
}

fn strip_comment_outside_quotes(line: &str) -> &str {
    let mut in_quotes = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => in_quotes = !in_quotes,
            b'\\' if in_quotes => {
                i += 1;
            }
            b'#' if !in_quotes => return line[..i].trim(),
            _ => {}
        }
        i += 1;
    }
    line.trim()
}

fn parse_quoted_value<'a>(raw: &'a str, key: &str) -> Result<&'a str, String> {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| format!("{key} must be a quoted string"))?;
    if inner.bytes().any(|b| b == b'"' || b == b'\\') {
        return Err(format!("{key} contains forbidden quote or backslash"));
    }
    Ok(inner)
}

/// Strictly parse `/etc/atrium/hardware.toml` (`<= 16 KiB`).
/// Refuses oversized input, invalid driver/PCI tokens, duplicate keys, or invalid booleans.
pub fn parse_hardware_toml(bytes: &[u8]) -> Result<HardwareDisplayProfile, String> {
    if bytes.len() > MAX_CONFIG_FILE_BYTES {
        return Err(format!(
            "hardware.toml exceeds {MAX_CONFIG_FILE_BYTES} bytes"
        ));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "hardware.toml is not valid UTF-8".to_string())?;

    let mut section: Option<String> = None;
    let mut safe_driver: Option<String> = None;
    let mut native_driver: Option<String> = None;
    let mut gpu_pci_loc: Option<String> = None;
    let mut trial_eligible: Option<bool> = None;

    for raw_line in text.lines() {
        let line = strip_comment_outside_quotes(raw_line.trim());
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let name = sec.trim();
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err(format!("invalid TOML section [{name}] in hardware.toml"));
            }
            section = Some(name.to_string());
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err("malformed line in hardware.toml".to_string());
        };
        let key = k.trim();
        let val = v.trim();

        // Only interpret [display] (or sectionless test snippets).
        if matches!(section.as_deref(), Some(s) if s != "display") {
            continue;
        }

        match key {
            "safe_driver" => {
                if safe_driver.is_some() {
                    return Err("duplicate safe_driver in hardware.toml".to_string());
                }
                let tok = parse_quoted_value(val, "safe_driver")?;
                if !is_valid_driver_token(tok) {
                    return Err(format!("invalid safe_driver token: {tok:?}"));
                }
                safe_driver = Some(tok.to_string());
            }
            "native_driver" => {
                if native_driver.is_some() {
                    return Err("duplicate native_driver in hardware.toml".to_string());
                }
                let tok = parse_quoted_value(val, "native_driver")?;
                if !is_valid_driver_token(tok) {
                    return Err(format!("invalid native_driver token: {tok:?}"));
                }
                native_driver = Some(tok.to_string());
            }
            "gpu_pci_loc" => {
                if gpu_pci_loc.is_some() {
                    return Err("duplicate gpu_pci_loc in hardware.toml".to_string());
                }
                let tok = parse_quoted_value(val, "gpu_pci_loc")?;
                if !is_valid_pci_loc(tok) {
                    return Err(format!("invalid gpu_pci_loc token: {tok:?}"));
                }
                gpu_pci_loc = Some(tok.to_string());
            }
            "trial_eligible" => {
                if trial_eligible.is_some() {
                    return Err("duplicate trial_eligible in hardware.toml".to_string());
                }
                trial_eligible = Some(match val {
                    "true" => true,
                    "false" => false,
                    _ => return Err(format!("invalid trial_eligible boolean: {val:?}")),
                });
            }
            _ => {}
        }
    }

    let safe_driver = safe_driver.ok_or_else(|| "hardware.toml missing safe_driver".to_string())?;
    let native_driver =
        native_driver.ok_or_else(|| "hardware.toml missing native_driver".to_string())?;
    let trial_eligible =
        trial_eligible.ok_or_else(|| "hardware.toml missing trial_eligible".to_string())?;

    Ok(HardwareDisplayProfile {
        safe_driver,
        native_driver,
        gpu_pci_loc,
        trial_eligible,
    })
}

/// Strictly parse `/var/db/atrium/gpu-trial.state` (`<= 16 KiB`).
/// Refuses oversized input, unknown/duplicate keys, unsupported schemas, and invalid tokens.
pub fn parse_gpu_trial_state(bytes: &[u8]) -> Result<GpuTrialLatchInfo, String> {
    if bytes.len() > MAX_CONFIG_FILE_BYTES {
        return Err(format!(
            "gpu-trial.state exceeds {MAX_CONFIG_FILE_BYTES} bytes"
        ));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "gpu-trial.state is not valid UTF-8".to_string())?;

    let mut schema: Option<u32> = None;
    let mut state: Option<TrialLatchState> = None;
    let mut driver: Option<String> = None;
    let mut attempts: Option<u32> = None;
    let mut reason: Option<String> = None;

    for raw_line in text.lines() {
        let line = strip_comment_outside_quotes(raw_line.trim());
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err("expected key = value line in gpu-trial.state".to_string());
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "schema" => {
                if schema.is_some() {
                    return Err("duplicate schema key in gpu-trial.state".to_string());
                }
                let ver: u32 = val
                    .parse()
                    .map_err(|_| "invalid schema integer in gpu-trial.state".to_string())?;
                if ver != 1 {
                    return Err(format!("unsupported gpu-trial.state schema {ver}"));
                }
                schema = Some(ver);
            }
            "state" => {
                if state.is_some() {
                    return Err("duplicate state key in gpu-trial.state".to_string());
                }
                let st = parse_quoted_value(val, "state")?;
                state = Some(match st {
                    "idle" => TrialLatchState::Idle,
                    "armed" => TrialLatchState::Armed,
                    "pending" => TrialLatchState::Pending,
                    "confirmed" => TrialLatchState::Confirmed,
                    "reverted" => TrialLatchState::Reverted,
                    other => return Err(format!("unknown gpu-trial state {other:?}")),
                });
            }
            "driver" => {
                if driver.is_some() {
                    return Err("duplicate driver key in gpu-trial.state".to_string());
                }
                let tok = parse_quoted_value(val, "driver")?;
                if !is_valid_driver_token(tok) {
                    return Err(format!("invalid driver token in gpu-trial.state: {tok:?}"));
                }
                driver = Some(tok.to_string());
            }
            "attempts" => {
                if attempts.is_some() {
                    return Err("duplicate attempts key in gpu-trial.state".to_string());
                }
                let n: u32 = val
                    .parse()
                    .map_err(|_| "invalid attempts integer in gpu-trial.state".to_string())?;
                attempts = Some(n);
            }
            "reason" => {
                if reason.is_some() {
                    return Err("duplicate reason key in gpu-trial.state".to_string());
                }
                let txt = parse_quoted_value(val, "reason")?;
                if !is_valid_reason(txt) {
                    return Err(format!("invalid reason in gpu-trial.state: {txt:?}"));
                }
                reason = Some(txt.to_string());
            }
            other => {
                return Err(format!("unknown key {other:?} in gpu-trial.state"));
            }
        }
    }

    let state = state.ok_or_else(|| "gpu-trial.state missing state".to_string())?;
    match state {
        TrialLatchState::Idle => {
            if driver.is_some() || reason.is_some() {
                return Err("idle state must not set driver or reason".to_string());
            }
        }
        TrialLatchState::Armed | TrialLatchState::Pending | TrialLatchState::Confirmed => {
            if reason.is_some() {
                return Err("non-reverted state must not set reason".to_string());
            }
            let Some(ref d) = driver else {
                return Err("gpu-trial.state missing driver".to_string());
            };
            if d == "none" {
                return Err("gpu-trial.state driver cannot be \"none\"".to_string());
            }
        }
        TrialLatchState::Reverted => {
            let Some(ref d) = driver else {
                return Err("reverted state missing driver".to_string());
            };
            if d == "none" {
                return Err("reverted state driver cannot be \"none\"".to_string());
            }
        }
    }

    Ok(GpuTrialLatchInfo {
        state,
        driver,
        attempts,
        reason,
    })
}

fn read_bounded_regular_file(path: &Path, label: &str) -> Result<Vec<u8>, io::Error> {
    let lmeta = fs::symlink_metadata(path)?;
    if lmeta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} must not be a symlink"),
        ));
    }
    if !lmeta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} is not a regular file"),
        ));
    }
    if lmeta.len() > MAX_CONFIG_FILE_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} exceeds {MAX_CONFIG_FILE_BYTES} bytes"),
        ));
    }
    let f = File::open(path)?;
    let fmeta = f.metadata()?;
    if !fmeta.is_file() || fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} changed while opening"),
        ));
    }
    let mut buf = Vec::with_capacity((lmeta.len() as usize).min(MAX_CONFIG_FILE_BYTES));
    f.take(MAX_CONFIG_FILE_BYTES as u64 + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_CONFIG_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} exceeds {MAX_CONFIG_FILE_BYTES} bytes"),
        ));
    }
    Ok(buf)
}

/// Strictly read both `/etc/atrium/hardware.toml` and `/var/db/atrium/gpu-trial.state`
/// (`<= 16 KiB` each), failing closed on oversized files, symlinks, or invalid tokens.
/// A missing (`NotFound`) latch file yields `latch: None`.
pub fn read_gpu_trial_status(
    hardware_path: &Path,
    state_path: &Path,
) -> Result<GpuTrialStatus, String> {
    let hw_bytes = read_bounded_regular_file(hardware_path, "hardware.toml")
        .map_err(|e| format!("could not read hardware.toml: {e}"))?;
    let hardware = parse_hardware_toml(&hw_bytes)?;

    let latch = match read_bounded_regular_file(state_path, "gpu-trial.state") {
        Ok(bytes) => Some(parse_gpu_trial_state(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("could not read gpu-trial.state: {e}")),
    };

    Ok(GpuTrialStatus { hardware, latch })
}

pub fn with_gpu(page: &Mutable<GpuTrialSection>, f: impl FnOnce(&mut GpuTrialSection)) {
    let mut g = page.get_cloned();
    f(&mut g);
    page.set(g);
}

impl CuriaView {
    pub(crate) fn gpu_trial_section(&self, ctx: &mut Ctx, x0: f32, pw: f32, y: &mut f32) {
        let gpu = self.gpu_trial.get_cloned();
        let t = ctx.theme;
        let (head, sub, guidance) = gpu.summary_lines();

        let confirming = matches!(gpu.phase, TrialArmPhase::Confirming);
        let has_guidance = guidance.is_some();
        let has_done = matches!(gpu.phase, TrialArmPhase::Done(_));
        let card_h = em(if confirming {
            176.0
        } else if has_guidance && has_done {
            132.0
        } else if has_guidance || has_done {
            116.0
        } else {
            84.0
        });

        card(ctx, x0, *y, pw, card_h);
        icon(ctx, x0 + em(16.0), *y + em(14.0), ph::MONITOR, 16.0, t.accent_fg());
        text(ctx, x0 + em(38.0), *y + em(22.0), "Graphics Driver", type_size::MD, Weight::Semibold, t.text_primary());
        text(ctx, x0 + em(16.0), *y + em(44.0), &head, type_size::SM, Weight::Medium, t.text_primary());
        text(ctx, x0 + em(16.0), *y + em(64.0), &sub, type_size::XS, Weight::Regular, t.text_secondary());

        let can_retry = matches!(&gpu.status, Some(Ok(st)) if st.can_retry())
            && !matches!(gpu.phase, TrialArmPhase::Confirming | TrialArmPhase::Arming);

        if can_retry {
            let label = "Retry Accelerated Graphics…";
            let bw = width(label, type_size::SM, Weight::Medium) + em(24.0);
            let pg = self.gpu_trial.clone();
            let sb_pg = self.secure_boot.clone();
            let sb_field = self.sb_confirm.clone();
            let sk_pg = self.security_keys.clone();
            let sk_field = self.sk_name.clone();
            button(ctx, x0 + pw - bw - em(16.0), *y + em(16.0), label, Look::Secondary, true, move || {
                // Keep <= 1 accent_fill CTA per window by closing other confirmation forms.
                sb_field.set(Default::default());
                with_sb(&sb_pg, SecureBootSection::cancel);
                sk_field.set(Default::default());
                crate::security_keys::with_sk(&sk_pg, crate::security_keys::SecurityKeysSection::cancel);
                with_gpu(&pg, GpuTrialSection::begin_confirm);
            });
        } else if matches!(gpu.phase, TrialArmPhase::Arming) {
            let label = "Arming…";
            let bw = width(label, type_size::SM, Weight::Medium) + em(24.0);
            button(ctx, x0 + pw - bw - em(16.0), *y + em(16.0), label, Look::Secondary, false, || {});
        }

        if let Some(ref g) = guidance {
            text(ctx, x0 + em(16.0), *y + em(88.0), g, type_size::XS, Weight::Regular, t.text_secondary());
        }

        match &gpu.phase {
            TrialArmPhase::Confirming => {
                let drv = match &gpu.status {
                    Some(Ok(st)) => st.hardware.native_driver.as_str(),
                    _ => "native_gpu",
                };
                let prompt = format!(
                    "Arm {drv} for a 15-second trial on next boot? If it fails, Safe Graphics restores automatically."
                );
                let prompt_y = if has_guidance { *y + em(112.0) } else { *y + em(92.0) };
                let btn_y = *y + em(134.0);
                text(ctx, x0 + em(16.0), prompt_y, &prompt, type_size::XS, Weight::Medium, t.text_primary());

                let pg1 = self.gpu_trial.clone();
                let pg2 = self.gpu_trial.clone();
                let cancel_w = width("Cancel", type_size::SM, Weight::Medium) + em(24.0);
                let arm_w = width("Arm GPU trial", type_size::SM, Weight::Medium) + em(24.0);
                let cx = x0 + pw - em(16.0) - cancel_w;
                let ax = cx - em(8.0) - arm_w;
                button(ctx, ax, btn_y, "Arm GPU trial", Look::Primary, true, move || {
                    with_gpu(&pg1, |g| {
                        g.confirm_arm();
                    });
                });
                button(ctx, cx, btn_y, "Cancel", Look::Secondary, true, move || {
                    with_gpu(&pg2, GpuTrialSection::cancel);
                });
            }
            TrialArmPhase::Done(Ok(msg)) => {
                let msg_y = if has_guidance { *y + em(108.0) } else { *y + em(88.0) };
                text(ctx, x0 + em(16.0), msg_y, msg, type_size::XS, Weight::Medium, t.accent_fg());
            }
            TrialArmPhase::Done(Err(err)) => {
                let msg_y = if has_guidance { *y + em(108.0) } else { *y + em(88.0) };
                text(ctx, x0 + em(16.0), msg_y, err, type_size::XS, Weight::Regular, t.danger_fg());
            }
            TrialArmPhase::Idle | TrialArmPhase::Arming => {}
        }

        *y += card_h + em(12.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "curia-gpu-trial-test-{}-{}-{n}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn status_with(
        native_driver: &str,
        trial_eligible: bool,
        latch_state: Option<TrialLatchState>,
    ) -> GpuTrialStatus {
        GpuTrialStatus {
            hardware: HardwareDisplayProfile {
                safe_driver: "atrium_bootfb".into(),
                native_driver: native_driver.into(),
                gpu_pci_loc: Some("pci0:3:0:0".into()),
                trial_eligible,
            },
            latch: latch_state.map(|state| GpuTrialLatchInfo {
                state,
                driver: if state == TrialLatchState::Idle {
                    None
                } else {
                    Some(native_driver.into())
                },
                attempts: Some(1),
                reason: if state == TrialLatchState::Reverted {
                    Some("previous trial did not confirm".into())
                } else {
                    None
                },
            }),
        }
    }

    #[test]
    fn hardware_toml_and_state_parsers_enforce_bounds_and_tokens() {
        let hw_raw = br#"
schema = 1

[firmware]
boot_method = "uefi"
tpm_tier_detected = "M"

[display]
safe_driver = "atrium_bootfb"
native_driver = "atrium_gpu_amd" # inline comment
gpu_pci_loc = "pci0:3:0:0"
trial_eligible = true

[input]
kmods = ["hidraw"]
"#;
        let hw = parse_hardware_toml(hw_raw).unwrap();
        assert_eq!(hw.safe_driver, "atrium_bootfb");
        assert_eq!(hw.native_driver, "atrium_gpu_amd");
        assert_eq!(hw.gpu_pci_loc.as_deref(), Some("pci0:3:0:0"));
        assert!(hw.trial_eligible);

        let st_raw = b"schema = 1\nstate = \"reverted\"\ndriver = \"atrium_gpu_amd\"\nattempts = 2\nreason = \"user reverted / timed out\"\n";
        let st = parse_gpu_trial_state(st_raw).unwrap();
        assert_eq!(st.state, TrialLatchState::Reverted);
        assert_eq!(st.driver.as_deref(), Some("atrium_gpu_amd"));
        assert_eq!(st.attempts, Some(2));
        assert_eq!(st.reason.as_deref(), Some("user reverted / timed out"));

        // Invalid driver tokens (>32 chars, uppercase, path traversal, shell metacharacters) rejected.
        assert!(!is_valid_driver_token(""));
        assert!(!is_valid_driver_token("Atrium_Gpu"));
        assert!(!is_valid_driver_token("../evil"));
        assert!(!is_valid_driver_token("atrium_gpu_amd;rm"));
        assert!(!is_valid_driver_token(&"a".repeat(33)));
        assert!(is_valid_driver_token(&"a".repeat(32)));

        assert!(parse_hardware_toml(
            b"[display]\nsafe_driver = \"atrium_bootfb\"\nnative_driver = \"../evil\"\ntrial_eligible = true\n"
        )
        .is_err());
        assert!(parse_hardware_toml(
            b"[display]\nsafe_driver = \"atrium_bootfb\"\nnative_driver = \"atrium_gpu_amd\"\ngpu_pci_loc = \"pci;rm\"\ntrial_eligible = true\n"
        )
        .is_err());
        assert!(parse_gpu_trial_state(
            b"schema = 1\nstate = \"reverted\"\ndriver = \"Atrium_Gpu\"\nreason = \"bad\"\n"
        )
        .is_err());
        assert!(parse_gpu_trial_state(
            b"schema = 1\nstate = \"armed\"\ndriver = \"none\"\n"
        )
        .is_err());

        // Oversized (> 16 KiB) rejected fail-closed both at parser and file reader layers.
        let oversized = vec![b' '; MAX_CONFIG_FILE_BYTES + 1];
        assert!(parse_hardware_toml(&oversized).is_err());
        assert!(parse_gpu_trial_state(&oversized).is_err());

        let dir = temp_dir("bounds");
        let hw_path = dir.join("hardware.toml");
        let st_path = dir.join("gpu-trial.state");
        fs::write(&hw_path, &oversized).unwrap();
        fs::write(&st_path, st_raw).unwrap();
        assert!(read_gpu_trial_status(&hw_path, &st_path).is_err());

        fs::write(&hw_path, hw_raw).unwrap();
        let st_link = dir.join("state-link");
        std::os::unix::fs::symlink(&st_path, &st_link).unwrap();
        assert!(read_gpu_trial_status(&hw_path, &st_link).is_err());

        // Missing state file yields latch: None, while missing hardware.toml fails closed.
        let missing_st = dir.join("missing.state");
        let ok = read_gpu_trial_status(&hw_path, &missing_st).unwrap();
        assert!(ok.latch.is_none());
        assert!(read_gpu_trial_status(&dir.join("missing.toml"), &missing_st).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpu_trial_section_eligibility_confirmation_and_arm_wants() {
        let mut g = GpuTrialSection::new();
        assert_eq!(g.take_wants(), vec![Want::Refresh]);

        // Ineligible or native_driver == "none" refuses confirmation.
        g.apply_status(Ok(status_with("none", false, Some(TrialLatchState::Reverted))));
        assert!(!g.status.as_ref().unwrap().as_ref().unwrap().can_retry());
        g.begin_confirm();
        assert!(matches!(g.phase, TrialArmPhase::Done(Err(_))));
        assert!(!g.confirm_arm());
        assert!(g.take_wants().is_empty());

        // Eligible + Reverted allows Confirming -> Arming + Want::ArmTrial.
        g.apply_status(Ok(status_with(
            "atrium_gpu_amd",
            true,
            Some(TrialLatchState::Reverted),
        )));
        assert!(g.status.as_ref().unwrap().as_ref().unwrap().can_retry());
        assert!(!g.confirm_arm());
        g.begin_confirm();
        assert_eq!(g.phase, TrialArmPhase::Confirming);
        assert!(g.take_wants().is_empty());

        g.cancel();
        assert_eq!(g.phase, TrialArmPhase::Idle);

        g.begin_confirm();
        assert!(g.confirm_arm());
        assert_eq!(g.phase, TrialArmPhase::Arming);
        assert_eq!(
            g.take_wants(),
            vec![Want::ArmTrial {
                driver: "atrium_gpu_amd".into()
            }]
        );

        g.apply_arm_result(Ok("Armed atrium_gpu_amd".into()));
        assert_eq!(g.phase, TrialArmPhase::Done(Ok("Armed atrium_gpu_amd".into())));
        assert_eq!(g.take_wants(), vec![Want::Refresh]);
    }
}
