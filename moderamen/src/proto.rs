//! Bounded, hostile-profile wire protocol for Moderamen (`docs/spec/game-mode.md` §§2, 11).
//!
//! Framing on every Moderamen Unix-domain socket is:
//!
//!   `[4-byte little-endian u32 length][<length> bytes UTF-8 JSON]`
//!
//! Lengths are validated (`1 <= len <= MAX_FRAME_BYTES`) *before* any payload
//! buffer is allocated, and all parsing avoids `unwrap`, `expect`, unchecked
//! indexing, and `as` casts on peer-supplied bytes.

use std::io::{self, ErrorKind, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Default WM control socket path (mounted exclusively into `forum-wm`).
pub const DEFAULT_WM_SOCKET: &str = "/var/run/atrium/moderamen-wm/moderamend-wm.sock";

/// Default read-only status socket path for cooperative batch daemons.
pub const DEFAULT_STATUS_SOCKET: &str = "/var/run/atrium/moderamen-status/moderamend-status.sock";

/// Default power policy & inhibitor control socket path (mounted into shell/session/apps).
pub const DEFAULT_POWER_SOCKET: &str = "/var/run/atrium/moderamen-power/moderamend-power.sock";

/// Expected `app_id` in the Portcullis launch registry for `forum-wm`.
pub const FORUM_WM_APP_ID: &str = "org.atrium.forum-wm";

/// Maximum accepted inbound/outbound wire frame size in bytes (16 KiB).
pub const MAX_FRAME_BYTES: u32 = 16 * 1024;

/// Maximum length of an owner username token.
pub const MAX_OWNER_LEN: usize = 64;

/// Maximum length of a persona token.
pub const MAX_PERSONA_LEN: usize = 32;

/// Maximum length of a jail name token.
pub const MAX_JAIL_NAME_LEN: usize = 128;

/// Maximum length of a denial reason string.
pub const MAX_REASON_LEN: usize = 256;

/// Maximum worker jails attached to a single `FocusLease`.
pub const MAX_WORKERS_PER_LEASE: usize = 64;

/// Maximum same-owner companion UIDs/jails attached to a single `FocusLease`.
pub const MAX_COMPANIONS_PER_LEASE: usize = 64;

/// Maximum background Tier U2 jails carried on a single `FocusLease`.
pub const MAX_BACKGROUND_JAILS: usize = 256;

/// Maximum `[[notifications]]` / `[[apps]]` entries accepted from `game-mode.toml`.
pub const MAX_CONFIG_ENTRIES: usize = 256;

/// Maximum number of named personas per user configured to lock on sleep.
pub const MAX_LOCK_PERSONAS: usize = 8;

/// Recommended `forum-wm -> moderamend` heartbeat cadence (2 s).
pub const DEFAULT_WM_HEARTBEAT_INTERVAL_MS: u64 = 2_000;

/// Maximum gap allowed before a missing `forum-wm` heartbeat revokes the lease (3 s).
pub const DEFAULT_WM_HEARTBEAT_TIMEOUT_MS: u64 = 3_000;

/// Debounce window for transient focus loss (2.5 s, within 2–3 s spec range).
pub const DEFAULT_FOCUS_DEBOUNCE_MS: u64 = 2_500;

/// Downstream lease TTL refreshed periodically by `moderamend` (8 s, within 5–10 s spec range).
pub const DEFAULT_DOWNSTREAM_TTL_MS: u64 = 8_000;

/// Interval at which `moderamend` refreshes downstream TTL leases (2.5 s).
pub const DEFAULT_DOWNSTREAM_REFRESH_MS: u64 = 2_500;

/// Immutable `(jail_name, jail_gen)` reference eliminating FreeBSD `jid` reuse races.
pub type JailRef = (String, u64);

/// Lease performance profile requested by `forum-wm` (`docs/spec/game-mode.md` §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseProfile {
    /// Full Game Mode contention shielding.
    InteractiveRealtime,
    /// Lighter profile reserved for fullscreen video playback.
    MediaPlayback,
}

/// How the `WmLeaseRequest` was triggered (`docs/spec/game-mode.md` §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationSource {
    /// True fullscreen + user-consented eligibility rule.
    Auto,
    /// Manual toggle (`Super+G`, bar toggle, `forum-ctl`, or Curia `Always`).
    Manual,
}

/// Request sent by `forum-wm` on `/var/run/atrium/moderamen-wm/moderamend-wm.sock`.
///
/// `forum-wm` supplies only focus/display metadata (`focused_uid`, `surface_id`,
/// `output_id`, etc.); `moderamend` resolves `owner`, `(jail_name, jail_gen)`,
/// `worker_jails[]`, and same-`owner` `companion_uids[]` authoritatively.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WmLeaseRequest {
    pub lease_id: u64,
    pub focused_uid: u32,
    pub surface_id: u32,
    pub output_id: u32,
    pub profile: LeaseProfile,
    pub target_period_us: u64,
    pub activated_by: ActivationSource,
}

/// Inbound frames accepted from an authenticated `forum-wm` peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WmFrame {
    /// Acquire or switch the active Focus Lease.
    Acquire(WmLeaseRequest),
    /// Periodic 2–3 s liveness heartbeat from `forum-wm`.
    Heartbeat { lease_id: u64 },
    /// Notify transient focus loss (starts 2–3 s debounce window).
    FocusLost { lease_id: u64 },
    /// Cancel transient focus-loss debounce when focus returns in time.
    FocusRegained { lease_id: u64 },
    /// Immediately release the active Focus Lease (Space switch, exit, toggle off).
    Revoke { lease_id: u64 },
}

/// Replies sent by `moderamend` to `forum-wm` on `moderamend-wm.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WmReply {
    Granted {
        lease_id: u64,
        owner: String,
        jail_name: String,
        jail_gen: u64,
    },
    HeartbeatOk {
        lease_id: u64,
    },
    FocusDebounce {
        lease_id: u64,
    },
    Revoked {
        lease_id: u64,
    },
    Denied {
        reason: String,
    },
}

fn default_true() -> bool {
    true
}

/// Per-app Tier 2 notification breakthrough entry from Curia `game-mode.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier2NotificationAllow {
    pub app_id: String,
    pub chime_only: bool,
}

/// Authoritatively resolved Focus Lease distributed downstream by `moderamend`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusLease {
    pub lease_id: u64,
    pub owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    pub focused_uid: u32,
    pub game_jail: JailRef,
    #[serde(default)]
    pub worker_jails: Vec<JailRef>,
    #[serde(default)]
    pub worker_uids: Vec<u32>,
    #[serde(default)]
    pub companion_uids: Vec<u32>,
    #[serde(default)]
    pub companion_jails: Vec<(String, u64)>,
    #[serde(default)]
    pub background_jails: Vec<(String, u64)>,
    #[serde(default)]
    pub tier2_allow: Vec<Tier2NotificationAllow>,
    #[serde(default = "default_true")]
    pub background_io_shaping: bool,
    #[serde(default = "default_true")]
    pub background_net_shaping: bool,
    pub surface_id: u32,
    pub output_id: u32,
    pub profile: LeaseProfile,
    pub target_period_us: u64,
    pub activated_by: ActivationSource,
    pub ttl_ms: u64,
}

/// Read-only status snapshot emitted on `/var/run/atrium/moderamen-status/moderamend-status.sock`.
///
/// Cooperative daemons (`opifexd`, `memoryd`, Tessera scrub, `atrium-mail`)
/// treat `EOF` or `ECONNREFUSED` as inactive (fail-open).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub active: bool,
    pub owner: Option<String>,
    pub game_jail: Option<JailRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_jails: Vec<JailRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<LeaseProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<PowerStatusSnapshot>,
}

impl StatusSnapshot {
    /// Inactive baseline snapshot.
    pub fn inactive() -> Self {
        Self {
            active: false,
            owner: None,
            game_jail: None,
            worker_jails: Vec::new(),
            profile: None,
            power: None,
        }
    }

    /// Snapshot representing an active `FocusLease`.
    pub fn from_lease(lease: &FocusLease) -> Self {
        Self {
            active: true,
            owner: Some(lease.owner.clone()),
            game_jail: Some(lease.game_jail.clone()),
            worker_jails: lease.worker_jails.clone(),
            profile: Some(lease.profile),
            power: None,
        }
    }

    /// Attach an updated power status snapshot.
    pub fn with_power(mut self, power: PowerStatusSnapshot) -> Self {
        self.power = Some(power);
        self
    }
}

/// Posture selection mode (`docs/spec/power-and-sleep.md` D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum PostureMode {
    #[default]
    Auto,
    Manual { level: u8 },
}

/// Current idle pipeline stage (`moderamend` idle state machine).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IdleStage {
    #[default]
    Active,
    Dimmed,
    Locked,
    DisplayOff,
    Suspended,
}

/// Type of power inhibitor lease held by a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InhibitKind {
    /// Prevent display dim/lock/blank (also implies `SystemSleep` inhibition).
    DisplayBlank,
    /// Prevent automatic idle suspend while allowing display dim/off.
    SystemSleep,
}

/// ACPI AC/battery/lid/thermal supply state tracked by `moderamend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpiSupplyState {
    pub on_ac: bool,
    pub battery_percent: Option<u8>,
    pub battery_charging: bool,
    pub lid_open: bool,
    pub external_displays: u32,
    pub thermal_critical: bool,
}

impl Default for AcpiSupplyState {
    fn default() -> Self {
        Self {
            on_ac: true,
            battery_percent: None,
            battery_charging: false,
            lid_open: true,
            external_displays: 0,
            thermal_critical: false,
        }
    }
}

/// Configurable AC/battery idle and display timeouts (`0` disables that stage).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleTimeouts {
    pub ac_dim_secs: u64,
    pub ac_lock_secs: u64,
    /// D3 lock-to-display-off grace on AC (default `30` s).
    pub ac_lock_display_off_secs: u64,
    pub ac_suspend_secs: u64,
    pub bat_dim_secs: u64,
    pub bat_lock_secs: u64,
    /// D3 lock-to-display-off grace on battery (default `15` s).
    pub bat_lock_display_off_secs: u64,
    pub bat_suspend_secs: u64,
    pub dim_backlight_percent: u8,
    pub normal_backlight_percent: u8,
    pub low_battery_threshold: u8,
}

impl Default for IdleTimeouts {
    fn default() -> Self {
        Self {
            ac_dim_secs: 300,
            ac_lock_secs: 600,
            ac_lock_display_off_secs: 30,
            ac_suspend_secs: 0,
            bat_dim_secs: 120,
            bat_lock_secs: 180,
            bat_lock_display_off_secs: 15,
            bat_suspend_secs: 600,
            dim_backlight_percent: 20,
            normal_backlight_percent: 80,
            low_battery_threshold: 20,
        }
    }
}

impl IdleTimeouts {
    pub const MAX_TIMEOUT_SECS: u64 = 86_400;

    pub fn validate(&self) -> Result<(), &'static str> {
        for &t in &[
            self.ac_dim_secs,
            self.ac_lock_secs,
            self.ac_lock_display_off_secs,
            self.ac_suspend_secs,
            self.bat_dim_secs,
            self.bat_lock_secs,
            self.bat_lock_display_off_secs,
            self.bat_suspend_secs,
        ] {
            if t > Self::MAX_TIMEOUT_SECS {
                return Err("timeout exceeds 86400s");
            }
        }
        if self.dim_backlight_percent > 100 || self.normal_backlight_percent > 100 {
            return Err("backlight percentage exceeds 100");
        }
        if self.low_battery_threshold > 100 {
            return Err("low_battery_threshold exceeds 100");
        }
        Ok(())
    }
}

/// Power status snapshot returned on `moderamend-power.sock` and mirrored in `StatusSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerStatusSnapshot {
    pub posture_mode: PostureMode,
    pub baseline_posture: u8,
    pub stage: IdleStage,
    pub on_ac: bool,
    pub battery_percent: Option<u8>,
    pub battery_charging: bool,
    pub lid_open: bool,
    pub external_displays: u32,
    pub thermal_critical: bool,
    pub blank_inhibited: bool,
    pub sleep_inhibited: bool,
    pub active_inhibitors: usize,
    pub timeouts: IdleTimeouts,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lock_personas_on_sleep: Vec<String>,
}

/// Explicit user-requested power transition from session chrome (`forum-bar`, `vestibulum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserPowerAction {
    Lock,
    Suspend,
    Reboot,
    Shutdown,
}

/// Inbound frames accepted on `moderamend-power.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PowerFrame {
    QueryPower,
    AcquireInhibit {
        kind: InhibitKind,
        ttl_ms: u64,
        reason: String,
    },
    ReleaseInhibit {
        inhibit_id: u64,
    },
    SetPosture {
        mode: PostureMode,
    },
    SetTimeouts {
        timeouts: IdleTimeouts,
    },
    RequestAction {
        action: UserPowerAction,
    },
    NoteActivity,
    SetExternalDisplays {
        count: u32,
    },
    SetPersonaLockOnSleep {
        persona: String,
        lock: bool,
    },
}

/// Outbound replies emitted on `moderamend-power.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PowerReply {
    Status(PowerStatusSnapshot),
    InhibitOk {
        inhibit_id: u64,
        expires_in_ms: u64,
    },
    Released {
        inhibit_id: u64,
    },
    Ok,
    Denied {
        reason: String,
    },
}

fn has_dotdot(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'.' && bytes[i + 1] == b'.' {
            return true;
        }
        i += 1;
    }
    false
}

/// Validate a username/owner token: bounded ASCII `[a-zA-Z0-9._-]`, never `"*"` or `".."`.
pub fn valid_owner(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_OWNER_LEN
        && name != "*"
        && name != "."
        && name != ".."
        && !has_dotdot(name.as_bytes())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Validate a jail name token for safe use in downstream protocols (`rctl`, `pf`/dummynet).
pub fn valid_jail_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_JAIL_NAME_LEN
        && name != "."
        && name != ".."
        && !has_dotdot(name.as_bytes())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Validate a named persona token (`1..=32` of `[a-z0-9-]`, starting with `[a-z]`,
/// never `"personal"` or `"portal"` — matching `portcullis_peer::valid_person_persona`).
pub fn valid_persona_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PERSONA_LEN
        && name != "personal"
        && name != "portal"
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Validate a `JailRef` (`jail_name` token valid and `jail_gen != 0`).
pub fn valid_jail_ref(jail: &JailRef) -> bool {
    valid_jail_name(&jail.0) && jail.1 != 0
}

/// Validate scalar invariants on an inbound `WmLeaseRequest`.
pub fn validate_wm_request(req: &WmLeaseRequest) -> Result<(), &'static str> {
    if req.lease_id == 0 {
        return Err("lease_id must be non-zero");
    }
    if req.focused_uid < 1000 || req.focused_uid == u32::MAX {
        return Err("focused_uid out of user/app range");
    }
    if req.target_period_us != 0 && !(1_000..=1_000_000).contains(&req.target_period_us) {
        return Err("target_period_us out of bounds");
    }
    Ok(())
}

/// Truncate an error reason to `MAX_REASON_LEN` at a UTF-8 char boundary.
pub fn bound_reason(reason: &str) -> String {
    if reason.len() <= MAX_REASON_LEN {
        return reason.to_string();
    }
    let mut end = MAX_REASON_LEN;
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason.get(..end).unwrap_or("denied").to_string()
}

/// Pure pre-allocation check for inbound frame lengths (`1..=max_bytes.min(MAX_FRAME_BYTES)`).
pub fn check_frame_len(len: u32, max_bytes: u32) -> Result<usize, &'static str> {
    let capped = max_bytes.min(MAX_FRAME_BYTES);
    if len == 0 || len > capped {
        return Err("frame length out of bounds");
    }
    usize::try_from(len).map_err(|_| "frame length exceeds usize")
}

/// Validate an inbound frame length `len` against `1..=max_bytes.min(MAX_FRAME_BYTES)`.
pub fn validate_frame_len(len: u32, max_bytes: u32) -> io::Result<usize> {
    let capped = max_bytes.min(MAX_FRAME_BYTES);
    check_frame_len(len, max_bytes).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("frame length {len} outside 1..={capped}"),
        )
    })
}

/// Read one `[u32 LE len][JSON]` frame with strict pre-allocation size bounds.
///
/// Returns `Ok(None)` only on clean EOF at a frame boundary (0 header bytes read).
/// Rejects truncated headers, zero-length frames, frames exceeding `max_bytes`,
/// and malformed JSON without panicking or casting peer-controlled sizes with `as`.
pub fn read_frame_bounded<T: DeserializeOwned, R: Read>(
    reader: &mut R,
    max_bytes: u32,
) -> io::Result<Option<T>> {
    let mut hdr = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        let slice = hdr
            .get_mut(read..)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "header index out of bounds"))?;
        match reader.read(slice) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "truncated frame length header",
                ));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }

    let len = u32::from_le_bytes(hdr);
    let len_usize = validate_frame_len(len, max_bytes)?;
    let mut body = vec![0u8; len_usize];
    reader.read_exact(&mut body)?;

    let parsed = serde_json::from_slice::<T>(&body)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("malformed frame json: {e}")))?;
    Ok(Some(parsed))
}

/// Convenience wrapper for `read_frame_bounded` using `MAX_FRAME_BYTES`.
pub fn read_frame<T: DeserializeOwned, R: Read>(reader: &mut R) -> io::Result<Option<T>> {
    read_frame_bounded(reader, MAX_FRAME_BYTES)
}

/// Write one `[u32 LE len][JSON]` frame, refusing payloads larger than `MAX_FRAME_BYTES`.
pub fn write_frame<T: Serialize, W: Write>(writer: &mut W, msg: &T) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(ErrorKind::InvalidInput, format!("serialize frame: {e}")))?;
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame too large for u32"))?;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("outbound frame length {len} outside 1..={MAX_FRAME_BYTES}"),
        ));
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(&body);
    writer.write_all(&frame)?;
    writer.flush()
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_validate_wm_request() {
        let lease_id: u64 = kani::any();
        let focused_uid: u32 = kani::any();
        let surface_id: u32 = kani::any();
        let output_id: u32 = kani::any();
        let target_period_us: u64 = kani::any();
        let profile = if kani::any() {
            LeaseProfile::InteractiveRealtime
        } else {
            LeaseProfile::MediaPlayback
        };
        let activated_by = if kani::any() {
            ActivationSource::Auto
        } else {
            ActivationSource::Manual
        };

        let req = WmLeaseRequest {
            lease_id,
            focused_uid,
            surface_id,
            output_id,
            profile,
            target_period_us,
            activated_by,
        };
        let res = validate_wm_request(&req);
        let period_ok = target_period_us == 0 || (1_000..=1_000_000).contains(&target_period_us);
        let expected_ok = lease_id != 0 && focused_uid >= 1000 && focused_uid != u32::MAX && period_ok;
        assert_eq!(res.is_ok(), expected_ok);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_valid_owner_and_jail_tokens() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: all bytes in `raw[..len]` are assumed ASCII (`< 0x80`).
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        if valid_owner(s) {
            assert!(!s.is_empty() && s.len() <= MAX_OWNER_LEN);
            assert!(s != "*" && s != "." && s != ".." && !has_dotdot(s.as_bytes()));
            assert!(valid_jail_name(s));
        }
        assert!(!valid_owner(""));
        assert!(!valid_owner("*"));
        assert!(!valid_owner("."));
        assert!(!valid_owner(".."));
        assert!(!valid_jail_name("a..b"));
    }

    #[kani::proof]
    fn prove_frame_bounds_reject_zero_and_oversized() {
        let raw_len: u32 = kani::any();
        let max_bytes: u32 = kani::any();
        let capped = max_bytes.min(MAX_FRAME_BYTES);
        let res = check_frame_len(raw_len, max_bytes);
        if raw_len == 0 || raw_len > capped {
            assert!(res.is_err());
        } else {
            assert_eq!(res.unwrap(), raw_len as usize);
        }
        assert!(capped <= MAX_FRAME_BYTES);
    }
}
