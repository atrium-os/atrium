//! Forum WM Game Mode controller & Moderamen wire client
//! (`docs/spec/game-mode.md` §§2.2–2.3, 7, 9.1, 11).
//!
//! Coordinates Focus Lease acquisition, `2–3 s` liveness heartbeats,
//! `2–3 s` transient focus-loss debounce, and immediate revocation on
//! Space switch, seat lock, surface exit, or manual toggle (`Super+G` /
//! `forum-ctl game-mode`).
//!
//! Wire format matches `moderamen::proto` (`[u32 LE len][UTF-8 JSON]`,
//! bounded by `MAX_FRAME_BYTES = 16384`).

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use fresco_protocol::{WmOutput, WmRole, WmSurfaceInfo, WmWindowActivity};
use serde::{Deserialize, Serialize};

/// Default socket path for `forum-wm -> moderamend` (`docs/spec/game-mode.md` §2.1).
pub const DEFAULT_WM_SOCKET: &str = "/var/run/atrium/moderamen-wm/moderamend-wm.sock";

/// Maximum frame length in bytes (`moderamen::proto::MAX_FRAME_BYTES`).
pub const MAX_FRAME_BYTES: u32 = 16 * 1024;

/// Heartbeat cadence sent to `moderamend` while a lease is active (2 s, within 2–3 s spec).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(2_000);

/// Transient focus-loss debounce window before revoking (2.5 s, within 2–3 s spec).
pub const FOCUS_DEBOUNCE: Duration = Duration::from_millis(2_500);

/// Brief HUD pill auto-dismissal duration (`docs/spec/game-mode.md` §10: ~2 s).
pub const HUD_PILL_DURATION: Duration = Duration::from_millis(2_000);

/// Text shown on Game Mode activation pill (`docs/spec/game-mode.md` §10).
pub const HUD_PILL_ACTIVE_TEXT: &str = "Game Mode active \u{00b7} Super+G";

/// Text shown on Game Mode deactivation/toggle-off pill.
pub const HUD_PILL_OFF_TEXT: &str = "Game Mode off";

/// Default telemetry JSON file read for the optional `game_mode_hud` overlay.
pub const DEFAULT_TELEMETRY_PATH: &str = "/var/run/atrium/fresco-stats/stutter.json";
const LEGACY_TELEMETRY_PATH: &str = "/var/run/atrium/frescod/stutter-stats.json";

/// Maximum telemetry snapshot file size (`16 KiB`).
pub const MAX_TELEMETRY_BYTES: usize = 16 * 1024;

/// Fallback text when `game_mode_hud = true` and no live telemetry snapshot is present.
pub const PERF_HUD_FALLBACK_TEXT: &str = "GM \u{00b7} HUD active";

/// Resolve telemetry snapshot path (`$FORUM_STUTTER_TELEMETRY` ->
/// `$FRESCOD_FRAME_STATS_JSON` -> `/var/run/atrium/fresco-stats/stutter.json`).
pub fn default_telemetry_path() -> PathBuf {
    for var in ["FORUM_STUTTER_TELEMETRY", "FRESCOD_FRAME_STATS_JSON"] {
        if let Ok(p) = std::env::var(var) {
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
    }
    let primary = PathBuf::from(DEFAULT_TELEMETRY_PATH);
    if std::fs::symlink_metadata(&primary).is_ok() {
        return primary;
    }
    let legacy = PathBuf::from(LEGACY_TELEMETRY_PATH);
    if std::fs::symlink_metadata(&legacy).is_ok() {
        return legacy;
    }
    primary
}

/// Default socket I/O timeout so `forum-wm`'s 60 Hz poller never stalls on a hung peer.
const SOCKET_IO_TIMEOUT: Duration = Duration::from_millis(200);

/// Resolve `moderamend-wm.sock` (`$MODERAMEN_WM_SOCK` -> default path).
pub fn default_moderamen_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("MODERAMEN_WM_SOCK") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(DEFAULT_WM_SOCKET)
}

/// Per-app Game Mode policy override (Curia › Apps / `forum.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppGameModePolicy {
    #[default]
    Auto,
    Always,
    Never,
}

/// Lease performance profile (`moderamen::proto::LeaseProfile`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseProfile {
    InteractiveRealtime,
    MediaPlayback,
}

/// Activation source (`moderamen::proto::ActivationSource`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationSource {
    Auto,
    Manual,
}

/// `WmLeaseRequest` sent by `forum-wm` to `moderamend` (`docs/spec/game-mode.md` §2.2).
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

/// Outbound frames on `/var/run/atrium/moderamen-wm/moderamend-wm.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WmFrame {
    Acquire(WmLeaseRequest),
    Heartbeat { lease_id: u64 },
    FocusLost { lease_id: u64 },
    FocusRegained { lease_id: u64 },
    Revoke { lease_id: u64 },
}

/// Inbound replies from `moderamend` on `moderamend-wm.sock`.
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

/// Bounded `[u32 LE len][UTF-8 JSON]` frame writer.
pub fn write_frame<T: Serialize, W: Write>(writer: &mut W, msg: &T) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(ErrorKind::InvalidInput, format!("serialize frame: {e}")))?;
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame too large for u32"))?;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("frame length {len} outside 1..={MAX_FRAME_BYTES}"),
        ));
    }
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// Bounded `[u32 LE len][UTF-8 JSON]` frame reader (validates length before allocation).
pub fn read_frame<T: serde::de::DeserializeOwned, R: Read>(reader: &mut R) -> io::Result<Option<T>> {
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
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame length {len} outside 1..={MAX_FRAME_BYTES}"),
        ));
    }
    let len_usize = usize::try_from(len)
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "frame length exceeds usize"))?;
    let mut body = vec![0u8; len_usize];
    reader.read_exact(&mut body)?;
    let parsed = serde_json::from_slice::<T>(&body)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("malformed json: {e}")))?;
    Ok(Some(parsed))
}

/// Determine whether `surface` is in **true fullscreen** (`zoomed` or `full_screen_on`),
/// explicitly returning `false` for Forum's default stacked work-area layout.
pub fn is_true_fullscreen(
    surface: &WmSurfaceInfo,
    zoomed: Option<u32>,
    mons: &[WmOutput],
) -> bool {
    if zoomed == Some(surface.surface_id) {
        return true;
    }
    surface.full_screen_on != 0
        && surface.role == WmRole::Document
        && (mons.is_empty() || mons.iter().any(|m| m.identity == surface.full_screen_on))
}

/// Inputs evaluated for Game Mode eligibility & focus tracking on a reconcile tick.
#[derive(Debug, Clone)]
pub struct FocusContext {
    pub focused_surface_id: u32,
    pub focused_uid: u32,
    pub focused_app_id: String,
    pub focused_output_id: u32,
    pub target_period_us: u64,
    pub true_fullscreen: bool,
    pub app_policy: AppGameModePolicy,
    pub consented_manifest_hint: bool,
    pub auto_detect_enabled: bool,
    pub f6_or_high_cadence: bool,
    pub pad_claimed: bool,
    pub seat_unlocked: bool,
    pub active_surfaces: Vec<u32>,
}

impl FocusContext {
    pub fn surface_exists(&self, surface_id: u32) -> bool {
        self.active_surfaces.contains(&surface_id)
    }

    /// True if automatic activation rules (`docs/spec/game-mode.md` §2.3) are met.
    pub fn auto_eligible(&self) -> bool {
        if !self.seat_unlocked || self.focused_surface_id == 0 {
            return false;
        }
        match self.app_policy {
            AppGameModePolicy::Never => return false,
            AppGameModePolicy::Always => return true,
            AppGameModePolicy::Auto => {}
        }
        if !self.true_fullscreen {
            return false;
        }
        if self.consented_manifest_hint {
            return true;
        }
        self.auto_detect_enabled && self.f6_or_high_cadence && self.pad_claimed
    }
}

/// Compute `f6_or_high_cadence` for a surface from `frescod` activity entries.
pub fn has_f6_or_high_cadence(
    surface: &WmSurfaceInfo,
    activities: &[WmWindowActivity],
) -> bool {
    activities.iter().any(|a| {
        (a.window_id == surface.surface_id && (a.f6_active || a.high_cadence))
            || (surface.owner_uid != 0 && a.uid == surface.owner_uid && a.f6_active)
    })
}

/// Transport sink for `WmFrame` messages (`moderamend-wm.sock` or test mock).
pub trait ModeramenSink: Send {
    fn send(&mut self, frame: &WmFrame) -> io::Result<Option<WmReply>>;
}

/// Persistent Unix-domain client to `/var/run/atrium/moderamen-wm/moderamend-wm.sock`.
pub struct ModeramenSocketSink {
    sock_path: PathBuf,
    conn: Option<UnixStream>,
}

impl ModeramenSocketSink {
    pub fn new(sock_path: impl Into<PathBuf>) -> Self {
        Self {
            sock_path: sock_path.into(),
            conn: None,
        }
    }

    fn send_once(&mut self, frame: &WmFrame) -> io::Result<Option<WmReply>> {
        if self.conn.is_none() {
            let s = UnixStream::connect(&self.sock_path)?;
            let _ = s.set_read_timeout(Some(SOCKET_IO_TIMEOUT));
            let _ = s.set_write_timeout(Some(SOCKET_IO_TIMEOUT));
            self.conn = Some(s);
        }
        let stream = self
            .conn
            .as_mut()
            .ok_or_else(|| io::Error::new(ErrorKind::NotConnected, "moderamend socket closed"))?;
        write_frame(stream, frame)?;
        match read_frame::<WmReply, _>(stream)? {
            Some(reply) => Ok(Some(reply)),
            None => Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "moderamend closed connection without reply",
            )),
        }
    }
}

impl ModeramenSink for ModeramenSocketSink {
    fn send(&mut self, frame: &WmFrame) -> io::Result<Option<WmReply>> {
        match self.send_once(frame) {
            Ok(reply) => Ok(reply),
            Err(_) => {
                // Retry once on stale/reset socket before giving up cleanly.
                self.conn = None;
                let res = self.send_once(frame);
                if res.is_err() {
                    self.conn = None;
                }
                res
            }
        }
    }
}

/// No-op sink for unit tests that only exercise layout/WM state.
#[derive(Default)]
pub struct NullModeramenSink;

impl ModeramenSink for NullModeramenSink {
    fn send(&mut self, _frame: &WmFrame) -> io::Result<Option<WmReply>> {
        Ok(None)
    }
}

#[derive(Debug, Clone)]
struct ActiveLease {
    lease_id: u64,
    surface_id: u32,
    focused_uid: u32,
    output_id: u32,
    target_period_us: u64,
    activated_by: ActivationSource,
    last_heartbeat: Instant,
    focus_lost_since: Option<Instant>,
}

/// Snapshot of current Game Mode state (for `forum-ctl` / HUD routing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GameModeStatus {
    pub active: bool,
    pub manual: bool,
    pub surface_id: u32,
    pub output_id: u32,
}

/// Brief non-focusable HUD pill snapshot (`WmRole::Hud` on `output_id`, ~2 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudPillState {
    pub visible: bool,
    pub active: bool,
    pub text: &'static str,
    pub output_id: u32,
    pub non_focusable: bool,
    pub remaining_ms: u64,
}

impl HudPillState {
    pub const fn hidden() -> Self {
        Self {
            visible: false,
            active: false,
            text: "",
            output_id: 0,
            non_focusable: true,
            remaining_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ActiveHudPill {
    active: bool,
    text: &'static str,
    output_id: u32,
    expires_at: Instant,
}

/// Optional lightweight single-line `WmRole::Hud` performance/stutter HUD state.
/// Visible only when BOTH `game_mode_hud == true` AND Game Mode is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerfHudState {
    pub visible: bool,
    pub output_id: u32,
    pub text: String,
    pub non_focusable: bool,
}

impl PerfHudState {
    pub const fn hidden() -> Self {
        Self {
            visible: false,
            output_id: 0,
            text: String::new(),
            non_focusable: true,
        }
    }
}

fn read_bounded_regular_telemetry(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() > MAX_TELEMETRY_BYTES as u64 {
        return None;
    }
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c_path` is valid NUL-terminated UTF-8/bytes; `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`
    // rejects symlinks and never blocks on a FIFO or device node.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd >= 0` is a freshly opened owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let fmeta = file.metadata().ok()?;
    if !fmeta.file_type().is_file() || fmeta.len() > MAX_TELEMETRY_BYTES as u64 {
        return None;
    }
    let mut buf = Vec::with_capacity((fmeta.len() as usize).min(MAX_TELEMETRY_BYTES) + 1);
    file.take((MAX_TELEMETRY_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_TELEMETRY_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn short_attribution_tag(raw: &str) -> Option<&'static str> {
    match raw {
        "smooth" | "Smooth" => Some("smooth"),
        "gpu_workload_bound" | "workload_bound" | "GPU-Bound Saturation" => Some("workload-bound"),
        "preventable_contention" | "Preventable Contention" => Some("contention"),
        "application_or_display_stutter" | "App / Display Stutter" => Some("app-stutter"),
        _ => None,
    }
}

/// Format one compact single-line performance HUD string from either
/// `atrium-inspect` `StutterReport` JSON or `frescod` `StutterAttributionSnapshot` JSON.
pub fn format_perf_hud_line(json_text: &str) -> String {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json_text) else {
        return PERF_HUD_FALLBACK_TEXT.to_string();
    };
    let Some(obj) = val.as_object() else {
        return PERF_HUD_FALLBACK_TEXT.to_string();
    };

    let fs_obj = obj
        .get("frame_stats")
        .and_then(|v| v.as_object())
        .unwrap_or(obj);

    let f64_field = |k: &str| fs_obj.get(k).and_then(|v| v.as_f64()).filter(|v| v.is_finite() && *v >= 0.0);
    let u64_field = |k: &str| fs_obj.get(k).and_then(|v| v.as_u64());

    let target_us = u64_field("target_period_us").unwrap_or(0);
    let p50_ms = f64_field("p50_ms").or_else(|| f64_field("frame_p50_ms"));
    let fps = f64_field("frames_per_sec")
        .filter(|v| *v > 0.0)
        .or_else(|| p50_ms.filter(|v| *v > 0.1).map(|ms| 1000.0 / ms))
        .or_else(|| (target_us > 0).then(|| 1_000_000.0 / target_us as f64));
    let p99_ms = f64_field("p99_ms")
        .or_else(|| f64_field("frame_p99_9_ms"))
        .or_else(|| f64_field("p99_9_ms"))
        .or_else(|| f64_field("frame_p95_ms"))
        .or_else(|| f64_field("p95_ms"));

    let total_frames = u64_field("total_frames")
        .or_else(|| u64_field("total_vblanks"))
        .unwrap_or(0);
    let missed = u64_field("missed_vblanks").unwrap_or(0);
    let tag = obj
        .get("class")
        .and_then(|v| v.as_str())
        .and_then(short_attribution_tag)
        .or_else(|| {
            if total_frames == 0 {
                None
            } else if missed > 0 {
                Some("contention")
            } else {
                Some("smooth")
            }
        });

    let (Some(fps_v), Some(p99_v)) = (fps, p99_ms) else {
        return PERF_HUD_FALLBACK_TEXT.to_string();
    };
    let mut line = format!("GM \u{00b7} {fps_v:.0} fps \u{00b7} p99 {p99_v:.1} ms");
    if let Some(cls) = tag {
        line.push_str(" \u{00b7} ");
        line.push_str(cls);
    }
    line.chars().filter(|c| !c.is_control()).take(96).collect()
}

/// Read bounded `<= 16 KiB` `O_NOFOLLOW` regular telemetry JSON and format it,
/// falling back to `PERF_HUD_FALLBACK_TEXT` if absent/symlink/oversized/malformed.
pub fn read_perf_hud_line(path: &std::path::Path) -> String {
    match read_bounded_regular_telemetry(path) {
        Some(raw) => format_perf_hud_line(&raw),
        None => PERF_HUD_FALLBACK_TEXT.to_string(),
    }
}

/// Compute `PerfHudState`: visible only when BOTH `hud_enabled` AND `status.active`.
pub fn build_perf_hud(
    hud_enabled: bool,
    status: GameModeStatus,
    telemetry_path: &std::path::Path,
) -> PerfHudState {
    if !hud_enabled || !status.active || status.output_id == 0 {
        return PerfHudState::hidden();
    }
    PerfHudState {
        visible: true,
        output_id: status.output_id,
        text: read_perf_hud_line(telemetry_path),
        non_focusable: true,
    }
}

/// Pure state machine driving `WmLeaseRequest`, heartbeat, focus-loss debounce,
/// brief HUD pill lifecycle, and immediate revocation.
pub struct GameModeController {
    next_lease_id: u64,
    active: Option<ActiveLease>,
    suppressed_surface: Option<u32>,
    hud_pill: Option<ActiveHudPill>,
    sink: Box<dyn ModeramenSink>,
    /// The last refusal of a lease that was logged: an eligible game asks
    /// again at every sync, and the same answer is said once.
    refusal_said: Option<String>,
}

impl std::fmt::Debug for GameModeController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GameModeController")
            .field("active", &self.active)
            .field("suppressed_surface", &self.suppressed_surface)
            .field("hud_pill", &self.hud_pill)
            .finish()
    }
}

impl GameModeController {
    pub fn new(sink: Box<dyn ModeramenSink>) -> Self {
        Self {
            next_lease_id: 1,
            active: None,
            refusal_said: None,
            suppressed_surface: None,
            hud_pill: None,
            sink,
        }
    }

    pub fn status(&self) -> GameModeStatus {
        match &self.active {
            Some(a) => GameModeStatus {
                active: true,
                manual: a.activated_by == ActivationSource::Manual,
                surface_id: a.surface_id,
                output_id: a.output_id,
            },
            None => GameModeStatus {
                active: false,
                manual: false,
                surface_id: 0,
                output_id: 0,
            },
        }
    }

    /// Output id targeted by HUD pills / allowed Tier 1/2 toasts while active.
    pub fn active_output_id(&self) -> Option<u32> {
        self.active.as_ref().map(|a| a.output_id)
    }

    /// Non-focusable HUD pill state at `now` (`visible == false` once 2 s expires).
    pub fn hud_pill(&self, now: Instant) -> HudPillState {
        let Some(p) = self.hud_pill else {
            return HudPillState::hidden();
        };
        if now >= p.expires_at {
            return HudPillState::hidden();
        }
        HudPillState {
            visible: true,
            active: p.active,
            text: p.text,
            output_id: p.output_id,
            non_focusable: true,
            remaining_ms: p
                .expires_at
                .saturating_duration_since(now)
                .as_millis()
                .min(u64::MAX as u128) as u64,
        }
    }

    /// Output id targeted by a visible HUD pill (`"Game Mode active · Super+G"` or `"Game Mode off"`).
    pub fn hud_pill_output(&self, now: Instant) -> Option<u32> {
        let pill = self.hud_pill(now);
        pill.visible.then_some(pill.output_id)
    }

    fn prune_hud_pill(&mut self, now: Instant) {
        if self.hud_pill.is_some_and(|p| now >= p.expires_at) {
            self.hud_pill = None;
        }
    }

    fn emit_hud_pill(&mut self, active: bool, output_id: u32, now: Instant) {
        self.hud_pill = Some(ActiveHudPill {
            active,
            text: if active {
                HUD_PILL_ACTIVE_TEXT
            } else {
                HUD_PILL_OFF_TEXT
            },
            output_id,
            expires_at: now + HUD_PILL_DURATION,
        });
    }

    fn alloc_lease_id(&mut self) -> u64 {
        let id = self.next_lease_id.max(1);
        self.next_lease_id = id.wrapping_add(1).max(1);
        id
    }

    fn send_frame_result(&mut self, frame: &WmFrame) -> io::Result<Option<WmReply>> {
        self.sink.send(frame)
    }

    fn should_drop_active(res: &io::Result<Option<WmReply>>) -> bool {
        matches!(
            res,
            Err(_) | Ok(Some(WmReply::Denied { .. } | WmReply::Revoked { .. }))
        )
    }

    fn acquire(&mut self, ctx: &FocusContext, by: ActivationSource, now: Instant) {
        if !ctx.seat_unlocked || ctx.focused_surface_id == 0 {
            return;
        }
        let was_active = self.active.is_some();
        let lease_id = self.alloc_lease_id();
        let req = WmLeaseRequest {
            lease_id,
            focused_uid: ctx.focused_uid,
            surface_id: ctx.focused_surface_id,
            output_id: ctx.focused_output_id,
            profile: LeaseProfile::InteractiveRealtime,
            target_period_us: ctx.target_period_us,
            activated_by: by,
        };
        // Require explicit Grant; both Ok(None) (NullModeramenSink) and Err(_) fail closed.
        match self.send_frame_result(&WmFrame::Acquire(req)) {
            Ok(Some(WmReply::Granted { .. })) => self.refusal_said = None,
            refused => {
                let why = match refused {
                    Ok(Some(WmReply::Denied { reason })) => format!("denied: {reason}"),
                    Ok(Some(_)) => "an answer that is not a grant".to_string(),
                    Ok(None) => "no Game Mode service".to_string(),
                    Err(e) => format!("the Game Mode service did not answer: {e}"),
                };
                if self.refusal_said.as_deref() != Some(why.as_str()) {
                    eprintln!("forum-wm: game mode: no lease for surface {} ({why})", ctx.focused_surface_id);
                    self.refusal_said = Some(why);
                }
                self.active = None;
                return;
            }
        }
        self.active = Some(ActiveLease {
            lease_id,
            surface_id: ctx.focused_surface_id,
            focused_uid: ctx.focused_uid,
            output_id: ctx.focused_output_id,
            target_period_us: ctx.target_period_us,
            activated_by: by,
            last_heartbeat: now,
            focus_lost_since: None,
        });
        if !was_active {
            self.emit_hud_pill(true, ctx.focused_output_id, now);
        } else if let Some(ref mut pill) = self.hud_pill {
            if now < pill.expires_at {
                pill.output_id = ctx.focused_output_id;
            }
        }
    }

    /// Immediately revoke any active lease (Space switch, lock, exit, manual off).
    pub fn revoke_immediate(&mut self) -> bool {
        let Some(active) = self.active.take() else {
            return false;
        };
        let _ = self.send_frame_result(&WmFrame::Revoke { lease_id: active.lease_id });
        true
    }

    /// Immediate revocation on Space switch (`Super+1..N` / swipe / activate).
    pub fn on_space_switch_at(&mut self, now: Instant) {
        self.suppressed_surface = None;
        if let Some(active) = self.active.take() {
            let _ = self.send_frame_result(&WmFrame::Revoke { lease_id: active.lease_id });
            self.emit_hud_pill(false, active.output_id, now);
        }
    }

    /// Immediate revocation on Space switch (`Super+1..N` / swipe / activate).
    pub fn on_space_switch(&mut self) {
        self.on_space_switch_at(Instant::now());
    }

    /// Immediate revocation on seat lock (`vestibulum --lock` / `ACTIVE_SESSION` locked).
    pub fn on_seat_locked(&mut self) {
        self.hud_pill = None;
        self.revoke_immediate();
    }

    /// Handle manual toggle (`Super+G` or `forum-ctl game-mode`).
    pub fn toggle_manual(&mut self, ctx: &FocusContext, now: Instant) -> GameModeStatus {
        self.prune_hud_pill(now);
        if let Some(active) = self.active.take() {
            let _ = self.send_frame_result(&WmFrame::Revoke { lease_id: active.lease_id });
            self.suppressed_surface = Some(active.surface_id);
            if ctx.seat_unlocked {
                self.emit_hud_pill(false, active.output_id, now);
            }
        } else if ctx.seat_unlocked && ctx.focused_surface_id != 0 {
            self.suppressed_surface = None;
            self.acquire(ctx, ActivationSource::Manual, now);
        }
        self.status()
    }

    /// Handle explicit manual on/off (`forum-ctl game-mode on|off`).
    pub fn set_manual(&mut self, on: bool, ctx: &FocusContext, now: Instant) -> GameModeStatus {
        self.prune_hud_pill(now);
        if on {
            self.suppressed_surface = None;
            match &self.active {
                Some(a) if a.surface_id == ctx.focused_surface_id => {
                    if a.activated_by != ActivationSource::Manual {
                        self.acquire(ctx, ActivationSource::Manual, now);
                    }
                }
                _ => {
                    self.acquire(ctx, ActivationSource::Manual, now);
                }
            }
        } else if let Some(active) = self.active.take() {
            let _ = self.send_frame_result(&WmFrame::Revoke { lease_id: active.lease_id });
            self.suppressed_surface = Some(active.surface_id);
            if ctx.seat_unlocked {
                self.emit_hud_pill(false, active.output_id, now);
            }
        }
        self.status()
    }

    /// Periodic / event-driven reconciliation of focus, heartbeats, debounce, and HUD pill timer.
    pub fn tick(&mut self, ctx: &FocusContext, now: Instant) -> GameModeStatus {
        self.prune_hud_pill(now);
        if !ctx.seat_unlocked {
            self.on_seat_locked();
            return self.status();
        }

        if let Some(mut active) = self.active.take() {
            if !ctx.surface_exists(active.surface_id) {
                let _ = self.send_frame_result(&WmFrame::Revoke { lease_id: active.lease_id });
                if self.suppressed_surface == Some(active.surface_id) {
                    self.suppressed_surface = None;
                }
                self.emit_hud_pill(false, active.output_id, now);
                return self.status();
            }

            if ctx.focused_surface_id != active.surface_id {
                let first_loss = active.focus_lost_since.is_none();
                let lost_at = *active.focus_lost_since.get_or_insert(now);
                if now.saturating_duration_since(lost_at) >= FOCUS_DEBOUNCE {
                    let _ = self.send_frame_result(&WmFrame::Revoke { lease_id: active.lease_id });
                    self.emit_hud_pill(false, active.output_id, now);
                    return self.status();
                }
                if first_loss {
                    let reply = self.send_frame_result(&WmFrame::FocusLost { lease_id: active.lease_id });
                    if Self::should_drop_active(&reply) {
                        self.emit_hud_pill(false, active.output_id, now);
                        return self.status();
                    }
                }
                if now.saturating_duration_since(active.last_heartbeat) >= HEARTBEAT_INTERVAL {
                    let reply = self.send_frame_result(&WmFrame::Heartbeat { lease_id: active.lease_id });
                    if Self::should_drop_active(&reply) {
                        self.emit_hud_pill(false, active.output_id, now);
                        return self.status();
                    }
                    active.last_heartbeat = now;
                }
                self.active = Some(active);
                return self.status();
            }

            // Focus is on the leased surface.
            if active.focus_lost_since.take().is_some() {
                let reply = self.send_frame_result(&WmFrame::FocusRegained { lease_id: active.lease_id });
                if Self::should_drop_active(&reply) {
                    self.emit_hud_pill(false, active.output_id, now);
                    return self.status();
                }
                active.last_heartbeat = now;
            }

            // If auto-activated and window left true fullscreen (or became Never), revoke immediately.
            if active.activated_by == ActivationSource::Auto
                && (ctx.app_policy == AppGameModePolicy::Never
                    || (!ctx.true_fullscreen && ctx.app_policy != AppGameModePolicy::Always))
            {
                let _ = self.send_frame_result(&WmFrame::Revoke { lease_id: active.lease_id });
                self.emit_hud_pill(false, active.output_id, now);
                return self.status();
            }

            // Re-acquire if monitor output or target refresh period changed.
            if active.output_id != ctx.focused_output_id
                || active.target_period_us != ctx.target_period_us
                || active.focused_uid != ctx.focused_uid
            {
                let by = active.activated_by;
                self.active = Some(active);
                self.acquire(ctx, by, now);
                return self.status();
            }

            if now.saturating_duration_since(active.last_heartbeat) >= HEARTBEAT_INTERVAL {
                let reply = self.send_frame_result(&WmFrame::Heartbeat { lease_id: active.lease_id });
                if Self::should_drop_active(&reply) {
                    self.emit_hud_pill(false, active.output_id, now);
                    return self.status();
                }
                active.last_heartbeat = now;
            }

            self.active = Some(active);
            return self.status();
        }

        // No active lease: clear suppression if focus moved elsewhere or window exited.
        if let Some(sup) = self.suppressed_surface {
            if !ctx.surface_exists(sup) || ctx.focused_surface_id != sup {
                self.suppressed_surface = None;
            }
        }

        if ctx.auto_eligible() && self.suppressed_surface != Some(ctx.focused_surface_id) {
            self.acquire(ctx, ActivationSource::Auto, now);
        }

        self.status()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default, Clone)]
    struct MockSink {
        sent: Arc<Mutex<Vec<WmFrame>>>,
        deny_next: bool,
    }

    impl ModeramenSink for MockSink {
        fn send(&mut self, frame: &WmFrame) -> io::Result<Option<WmReply>> {
            self.sent.lock().unwrap().push(frame.clone());
            if self.deny_next {
                self.deny_next = false;
                return Ok(Some(WmReply::Denied { reason: "denied".into() }));
            }
            let reply = match frame {
                WmFrame::Acquire(r) => WmReply::Granted {
                    lease_id: r.lease_id,
                    owner: "alice".into(),
                    jail_name: "app-game".into(),
                    jail_gen: 7,
                },
                WmFrame::Heartbeat { lease_id } => WmReply::HeartbeatOk { lease_id: *lease_id },
                WmFrame::FocusLost { lease_id } => WmReply::FocusDebounce { lease_id: *lease_id },
                WmFrame::FocusRegained { lease_id } => WmReply::HeartbeatOk { lease_id: *lease_id },
                WmFrame::Revoke { lease_id } => WmReply::Revoked { lease_id: *lease_id },
            };
            Ok(Some(reply))
        }
    }

    fn base_ctx(surface_id: u32) -> FocusContext {
        FocusContext {
            focused_surface_id: surface_id,
            focused_uid: 50001,
            focused_app_id: "org.test.game".into(),
            focused_output_id: 1,
            target_period_us: 8_333,
            true_fullscreen: true,
            app_policy: AppGameModePolicy::Auto,
            consented_manifest_hint: false,
            auto_detect_enabled: true,
            f6_or_high_cadence: true,
            pad_claimed: true,
            seat_unlocked: true,
            active_surfaces: vec![surface_id, 99],
        }
    }

    #[test]
    fn wire_frames_match_moderamen_json_tags() {
        let acq = WmFrame::Acquire(WmLeaseRequest {
            lease_id: 3,
            focused_uid: 50001,
            surface_id: 7,
            output_id: 1,
            profile: LeaseProfile::InteractiveRealtime,
            target_period_us: 8333,
            activated_by: ActivationSource::Auto,
        });
        let raw = serde_json::to_string(&acq).unwrap();
        assert!(raw.contains(r#""op":"acquire""#), "{raw}");
        assert!(raw.contains(r#""profile":"interactive_realtime""#), "{raw}");
        assert!(raw.contains(r#""activated_by":"auto""#), "{raw}");
        assert_eq!(serde_json::from_str::<WmFrame>(&raw).unwrap(), acq);

        for f in [
            WmFrame::Heartbeat { lease_id: 3 },
            WmFrame::FocusLost { lease_id: 3 },
            WmFrame::FocusRegained { lease_id: 3 },
            WmFrame::Revoke { lease_id: 3 },
        ] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &f).unwrap();
            assert_eq!(read_frame::<WmFrame, _>(&mut &buf[..]).unwrap(), Some(f));
        }
        // Oversized frame header refused before allocation.
        let huge = ((MAX_FRAME_BYTES + 1) as u32).to_le_bytes();
        assert_eq!(
            read_frame::<WmFrame, _>(&mut &huge[..]).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn stacked_layout_is_not_true_fullscreen_and_never_auto_triggers() {
        let s = WmSurfaceInfo {
            surface_id: 5,
            owner_app: "org.test.game".into(),
            owner_uid: 50001,
            role: WmRole::Document,
            rect: WmRectPlaceholder(),
            min_size: (0, 0),
            full_screen_on: 0,
        };
        assert!(!is_true_fullscreen(&s, None, &[]));
        assert!(is_true_fullscreen(&s, Some(5), &[]));
        let mut fs = s.clone();
        fs.full_screen_on = 20;
        assert!(is_true_fullscreen(&fs, None, &[]));

        let mut ctx = base_ctx(5);
        ctx.true_fullscreen = false; // default stacked layout
        assert!(!ctx.auto_eligible(), "stacked layout must not auto-trigger");
        ctx.consented_manifest_hint = true;
        assert!(!ctx.auto_eligible(), "even consented hint requires true fullscreen unless Always");
    }

    #[allow(non_snake_case)]
    fn WmRectPlaceholder() -> fresco_protocol::WmRect {
        fresco_protocol::WmRect { x: 0, y: 0, w: 1920, h: 1080 }
    }

    #[test]
    fn heartbeat_and_focus_loss_debounce_and_regain() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = MockSink { sent: Arc::clone(&sent), deny_next: false };
        let mut gm = GameModeController::new(Box::new(sink));
        let t0 = Instant::now();
        let ctx = base_ctx(5);

        let st = gm.tick(&ctx, t0);
        assert!(st.active && !st.manual && st.output_id == 1);
        assert!(matches!(sent.lock().unwrap().as_slice(), [WmFrame::Acquire(_)]));

        // No heartbeat yet at +1.5 s; heartbeat fires at +2.0 s.
        gm.tick(&ctx, t0 + Duration::from_millis(1500));
        assert_eq!(sent.lock().unwrap().len(), 1);
        gm.tick(&ctx, t0 + Duration::from_millis(2000));
        assert!(matches!(sent.lock().unwrap().last(), Some(WmFrame::Heartbeat { lease_id: 1 })));

        // Transient focus loss to surface 99 starts debounce, stays active within 2.5 s.
        let mut lost_ctx = ctx.clone();
        lost_ctx.focused_surface_id = 99;
        let t_loss = t0 + Duration::from_millis(2100);
        assert!(gm.tick(&lost_ctx, t_loss).active);
        assert!(matches!(sent.lock().unwrap().last(), Some(WmFrame::FocusLost { lease_id: 1 })));

        // Regain focus at +1.0 s -> FocusRegained, still active.
        assert!(gm.tick(&ctx, t_loss + Duration::from_millis(1000)).active);
        assert!(matches!(sent.lock().unwrap().last(), Some(WmFrame::FocusRegained { lease_id: 1 })));

        // Lose focus again and stay away past 2.5 s -> Revoke.
        let t_loss2 = t0 + Duration::from_millis(3500);
        assert!(gm.tick(&lost_ctx, t_loss2).active);
        assert!(!gm.tick(&lost_ctx, t_loss2 + Duration::from_millis(2500)).active);
        assert!(matches!(sent.lock().unwrap().last(), Some(WmFrame::Revoke { lease_id: 1 })));
    }

    #[test]
    fn immediate_revoke_on_space_switch_lock_exit_and_manual_toggle() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = MockSink { sent: Arc::clone(&sent), deny_next: false };
        let mut gm = GameModeController::new(Box::new(sink));
        let t0 = Instant::now();
        let ctx = base_ctx(5);

        // Manual toggle on windowed (non-fullscreen) surface works.
        let mut windowed = ctx.clone();
        windowed.true_fullscreen = false;
        windowed.f6_or_high_cadence = false;
        windowed.pad_claimed = false;
        let st = gm.toggle_manual(&windowed, t0);
        assert!(st.active && st.manual);

        // Space switch revokes immediately.
        gm.on_space_switch();
        assert!(!gm.status().active);
        assert!(matches!(sent.lock().unwrap().last(), Some(WmFrame::Revoke { .. })));

        // Re-acquire and lock seat -> immediate revoke.
        assert!(gm.toggle_manual(&windowed, t0 + Duration::from_secs(1)).active);
        let mut locked = windowed.clone();
        locked.seat_unlocked = false;
        assert!(!gm.tick(&locked, t0 + Duration::from_secs(2)).active);
        assert!(matches!(sent.lock().unwrap().last(), Some(WmFrame::Revoke { .. })));

        // Re-acquire and destroy surface -> immediate revoke.
        assert!(gm.toggle_manual(&windowed, t0 + Duration::from_secs(3)).active);
        let mut gone = windowed.clone();
        gone.active_surfaces = vec![99];
        assert!(!gm.tick(&gone, t0 + Duration::from_secs(4)).active);
        assert!(matches!(sent.lock().unwrap().last(), Some(WmFrame::Revoke { .. })));

        // Re-acquire and toggle off -> immediate revoke (no auto re-acquire while suppressed).
        assert!(gm.tick(&ctx, t0 + Duration::from_secs(5)).active);
        assert!(!gm.toggle_manual(&ctx, t0 + Duration::from_secs(6)).active);
        assert!(!gm.tick(&ctx, t0 + Duration::from_secs(7)).active, "suppressed until focus changes");
    }

    #[test]
    fn acquire_fails_closed_when_moderamen_unreachable_eof_or_denied() {
        enum Mode {
            ErrRefused,
            Eof,
            Denied,
        }
        struct FailingSink(Mode);
        impl ModeramenSink for FailingSink {
            fn send(&mut self, _frame: &WmFrame) -> io::Result<Option<WmReply>> {
                match self.0 {
                    Mode::ErrRefused => Err(io::Error::new(ErrorKind::ConnectionRefused, "down")),
                    Mode::Eof => Ok(None),
                    Mode::Denied => Ok(Some(WmReply::Denied {
                        reason: "denied".into(),
                    })),
                }
            }
        }

        let t0 = Instant::now();
        let ctx = base_ctx(5);
        for mode in [Mode::ErrRefused, Mode::Eof, Mode::Denied] {
            let mut gm = GameModeController::new(Box::new(FailingSink(mode)));
            let st = gm.tick(&ctx, t0);
            assert!(!st.active, "unacknowledged Acquire must fail closed");
            assert_eq!(gm.active_output_id(), None);
            let manual = gm.toggle_manual(&ctx, t0);
            assert!(!manual.active, "manual Acquire must also require Granted reply");
            assert_eq!(gm.active_output_id(), None);
            assert!(!gm.hud_pill(t0).visible, "denied Acquire must not emit HUD pill");
        }
    }

    #[test]
    fn hud_pill_emits_on_activate_and_release_targets_output_never_steals_focus_and_auto_dismisses() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = MockSink { sent: Arc::clone(&sent), deny_next: false };
        let mut gm = GameModeController::new(Box::new(sink));
        let t0 = Instant::now();
        let mut ctx = base_ctx(7);
        ctx.focused_output_id = 2;

        // 1. Activate on output 2 -> shows active pill for 2 s, non-focusable.
        assert!(gm.tick(&ctx, t0).active);
        let p = gm.hud_pill(t0);
        assert!(p.visible && p.active && p.non_focusable);
        assert_eq!(p.text, HUD_PILL_ACTIVE_TEXT);
        assert_eq!(p.output_id, 2);
        assert_eq!(gm.hud_pill_output(t0), Some(2));

        // Still visible just before 2 s; auto-dismissed at exactly t0 + 2 s.
        assert!(gm.hud_pill(t0 + Duration::from_millis(1999)).visible);
        assert!(gm.tick(&ctx, t0 + HUD_PILL_DURATION).active, "game mode stays active");
        assert!(!gm.hud_pill(t0 + HUD_PILL_DURATION).visible);
        assert_eq!(gm.hud_pill_output(t0 + HUD_PILL_DURATION), None);

        // 2. Toggle off (`Super+G` / `forum-ctl`) -> emits "Game Mode off" pill on output 2, auto-dismisses at +2 s.
        let t_off = t0 + Duration::from_secs(3);
        assert!(!gm.toggle_manual(&ctx, t_off).active);
        let off = gm.hud_pill(t_off);
        assert!(off.visible && !off.active && off.non_focusable);
        assert_eq!(off.text, HUD_PILL_OFF_TEXT);
        assert_eq!(off.output_id, 2);
        assert_eq!(gm.hud_pill_output(t_off), Some(2));

        let t_done = t_off + HUD_PILL_DURATION;
        gm.tick(&ctx, t_done);
        assert!(!gm.hud_pill(t_done).visible);
        assert_eq!(gm.hud_pill_output(t_done), None);

        // 3. Re-activate and lock seat -> pill clears immediately (no overlay over lock screen).
        ctx.focused_surface_id = 8;
        ctx.active_surfaces = vec![8];
        let t_re = t_done + Duration::from_millis(100);
        assert!(gm.toggle_manual(&ctx, t_re).active);
        assert!(gm.hud_pill(t_re).visible);
        let mut locked = ctx.clone();
        locked.seat_unlocked = false;
        assert!(!gm.tick(&locked, t_re + Duration::from_millis(50)).active);
        assert!(!gm.hud_pill(t_re + Duration::from_millis(50)).visible);
    }

    #[test]
    fn perf_hud_parses_bounded_telemetry_rejects_symlinks_oversize_and_requires_both_flags() {
        let dir = std::env::temp_dir().join(format!("forum-wm-perf-hud-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tele = dir.join("stutter.json");

        let active_st = GameModeStatus {
            active: true,
            manual: false,
            surface_id: 7,
            output_id: 2,
        };
        let inactive_st = GameModeStatus {
            active: false,
            manual: false,
            surface_id: 0,
            output_id: 0,
        };

        // Default (`game_mode_hud == false`) stays hidden even when Game Mode is active.
        assert!(!build_perf_hud(false, active_st, &tele).visible);
        // `game_mode_hud == true` while Game Mode is inactive stays hidden.
        assert!(!build_perf_hud(true, inactive_st, &tele).visible);

        // Missing file -> fallback `GM · HUD active`.
        let fb = build_perf_hud(true, active_st, &tele);
        assert!(fb.visible && fb.non_focusable && fb.output_id == 2);
        assert_eq!(fb.text, PERF_HUD_FALLBACK_TEXT);

        // `atrium-inspect` report JSON -> formatted single-line HUD.
        std::fs::write(
            &tele,
            r#"{"class":"gpu_workload_bound","frame_stats":{"frames_per_sec":60.0,"frame_p99_9_ms":16.2,"total_vblanks":120,"missed_vblanks":0}}"#,
        )
        .unwrap();
        let r1 = build_perf_hud(true, active_st, &tele);
        assert_eq!(r1.text, "GM \u{00b7} 60 fps \u{00b7} p99 16.2 ms \u{00b7} workload-bound");

        // `frescod` `StutterAttributionSnapshot` JSON -> formatted single-line HUD.
        std::fs::write(
            &tele,
            r#"{"total_frames":240,"missed_vblanks":2,"target_period_us":8333,"p50_ms":8.333,"p99_ms":11.4}"#,
        )
        .unwrap();
        let r2 = build_perf_hud(true, active_st, &tele);
        assert_eq!(r2.text, "GM \u{00b7} 120 fps \u{00b7} p99 11.4 ms \u{00b7} contention");

        // Oversized (> 16 KiB) telemetry falls back safely.
        let huge = format!("{{\"padding\":\"{}\"}}", "x".repeat(MAX_TELEMETRY_BYTES + 64));
        std::fs::write(&tele, huge).unwrap();
        assert_eq!(build_perf_hud(true, active_st, &tele).text, PERF_HUD_FALLBACK_TEXT);

        // Symlink telemetry rejected (`O_NOFOLLOW`) and falls back safely.
        let real = dir.join("real.json");
        std::fs::write(&real, r#"{"class":"smooth","frame_stats":{"frames_per_sec":120.0,"frame_p99_9_ms":8.3}}"#).unwrap();
        std::fs::remove_file(&tele).unwrap();
        std::os::unix::fs::symlink(&real, &tele).unwrap();
        assert_eq!(build_perf_hud(true, active_st, &tele).text, PERF_HUD_FALLBACK_TEXT);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn e2e_frescod_snapshot_drives_forum_wm_perf_hud_and_clears_on_release_lock_and_config_off() {
        let dir = std::env::temp_dir().join(format!("forum-wm-e2e-hud-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stutter_json = dir.join("stutter.json");

        // Exact JSON emitted by `frescod::frame_stats::StutterAttributionSnapshot::to_json()`.
        std::fs::write(
            &stutter_json,
            r#"{"total_frames":100,"missed_vblanks":0,"direct_scanout_frames":100,"composed_frames":0,"target_period_us":8333,"p50_ms":8.333,"p95_ms":8.900,"p99_ms":9.200,"p99_9_ms":9.500,"max_ms":9.500,"last_frame_ms":8.333,"sample_count":100}"#,
        )
        .unwrap();

        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut gm = GameModeController::new(Box::new(MockSink {
            sent: Arc::clone(&sent),
            deny_next: false,
        }));
        let t0 = Instant::now();
        let mut ctx = base_ctx(11);
        ctx.focused_output_id = 1;

        // Activate Game Mode with `game_mode_hud = true`.
        let st_active = gm.tick(&ctx, t0);
        assert!(st_active.active);
        let hud = build_perf_hud(true, st_active, &stutter_json);
        assert!(hud.visible && hud.non_focusable && hud.output_id == 1);
        assert_eq!(hud.text, "GM \u{00b7} 120 fps \u{00b7} p99 9.2 ms \u{00b7} smooth");

        // Config flips `game_mode_hud = false` -> immediate hidden state.
        assert_eq!(
            build_perf_hud(false, gm.status(), &stutter_json),
            PerfHudState::hidden()
        );

        // Seat locks while `game_mode_hud = true` -> Game Mode revokes -> immediate hidden state.
        let mut locked = ctx.clone();
        locked.seat_unlocked = false;
        let st_locked = gm.tick(&locked, t0 + Duration::from_millis(50));
        assert!(!st_locked.active);
        assert_eq!(
            build_perf_hud(true, st_locked, &stutter_json),
            PerfHudState::hidden()
        );

        // Re-activate manually and then release via toggle -> immediate hidden state.
        let st_re = gm.toggle_manual(&ctx, t0 + Duration::from_millis(100));
        assert!(st_re.active);
        assert!(build_perf_hud(true, st_re, &stutter_json).visible);
        let st_off = gm.toggle_manual(&ctx, t0 + Duration::from_millis(150));
        assert!(!st_off.active);
        assert_eq!(
            build_perf_hud(true, st_off, &stutter_json),
            PerfHudState::hidden()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn telemetry_fifo_fails_closed_without_blocking() {
        let dir = std::env::temp_dir().join(format!("forum-wm-fifo-hud-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("stutter.json");
        let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path inside this test's temp directory.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let t0 = Instant::now();
        assert!(read_bounded_regular_telemetry(&fifo).is_none());
        let active_status = GameModeStatus {
            active: true,
            manual: false,
            surface_id: 11,
            output_id: 1,
        };
        let hud = build_perf_hud(true, active_status, &fifo);
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert!(hud.visible);
        assert_eq!(hud.text, PERF_HUD_FALLBACK_TEXT);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn heartbeat_transport_error_fails_closed_when_moderamend_dies() {
        struct FailNextHeartbeatSink {
            fail_on_heartbeat: Arc<std::sync::atomic::AtomicBool>,
            fail_on_regained: Arc<std::sync::atomic::AtomicBool>,
        }
        impl ModeramenSink for FailNextHeartbeatSink {
            fn send(&mut self, frame: &WmFrame) -> io::Result<Option<WmReply>> {
                match frame {
                    WmFrame::Acquire(r) => Ok(Some(WmReply::Granted {
                        lease_id: r.lease_id,
                        owner: "alice".into(),
                        jail_name: "app-game".into(),
                        jail_gen: 1,
                    })),
                    WmFrame::Heartbeat { lease_id } => {
                        if self.fail_on_heartbeat.load(std::sync::atomic::Ordering::SeqCst) {
                            Err(io::Error::new(ErrorKind::BrokenPipe, "moderamend exited"))
                        } else {
                            Ok(Some(WmReply::HeartbeatOk { lease_id: *lease_id }))
                        }
                    }
                    WmFrame::FocusLost { lease_id } => Ok(Some(WmReply::FocusDebounce { lease_id: *lease_id })),
                    WmFrame::FocusRegained { lease_id } => {
                        if self.fail_on_regained.load(std::sync::atomic::Ordering::SeqCst) {
                            Err(io::Error::new(ErrorKind::BrokenPipe, "moderamend exited"))
                        } else {
                            Ok(Some(WmReply::HeartbeatOk { lease_id: *lease_id }))
                        }
                    }
                    WmFrame::Revoke { lease_id } => Ok(Some(WmReply::Revoked { lease_id: *lease_id })),
                }
            }
        }

        let fail_hb = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_rg = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut gm = GameModeController::new(Box::new(FailNextHeartbeatSink {
            fail_on_heartbeat: Arc::clone(&fail_hb),
            fail_on_regained: Arc::clone(&fail_rg),
        }));
        let t0 = Instant::now();
        let mut manual_ctx = base_ctx(5);
        manual_ctx.true_fullscreen = false;
        manual_ctx.f6_or_high_cadence = false;
        manual_ctx.pad_claimed = false;

        // 1. Focused Heartbeat transport error fails closed, emits off pill, and clears Perf HUD.
        let st = gm.set_manual(true, &manual_ctx, t0);
        assert!(st.active && st.manual);
        fail_hb.store(true, std::sync::atomic::Ordering::SeqCst);
        let t_dead = t0 + HEARTBEAT_INTERVAL;
        let dead_st = gm.tick(&manual_ctx, t_dead);
        assert!(!dead_st.active, "focused heartbeat Err must fail closed");
        assert!(!gm.status().active);
        let pill = gm.hud_pill(t_dead);
        assert!(pill.visible && !pill.active && pill.text == HUD_PILL_OFF_TEXT && pill.output_id == 1);
        assert_eq!(
            build_perf_hud(true, gm.status(), std::path::Path::new("/nonexistent")),
            PerfHudState::hidden()
        );

        // 2. Focus-lost Heartbeat transport error also fails closed.
        fail_hb.store(false, std::sync::atomic::Ordering::SeqCst);
        let t1 = t_dead + Duration::from_secs(3);
        assert!(gm.set_manual(true, &manual_ctx, t1).active);
        let mut lost_ctx = manual_ctx.clone();
        lost_ctx.focused_surface_id = 99;
        assert!(gm.tick(&lost_ctx, t1 + Duration::from_millis(100)).active);
        fail_hb.store(true, std::sync::atomic::Ordering::SeqCst);
        let t_lost_hb = t1 + HEARTBEAT_INTERVAL;
        let dead_lost = gm.tick(&lost_ctx, t_lost_hb);
        assert!(!dead_lost.active, "focus-lost heartbeat Err must fail closed");
        assert!(gm.hud_pill(t_lost_hb).visible && !gm.hud_pill(t_lost_hb).active);

        // 3. FocusRegained transport error also fails closed.
        fail_hb.store(false, std::sync::atomic::Ordering::SeqCst);
        let t2 = t_lost_hb + Duration::from_secs(3);
        assert!(gm.set_manual(true, &manual_ctx, t2).active);
        assert!(gm.tick(&lost_ctx, t2 + Duration::from_millis(100)).active);
        fail_rg.store(true, std::sync::atomic::Ordering::SeqCst);
        let t_rg = t2 + Duration::from_millis(200);
        let dead_rg = gm.tick(&manual_ctx, t_rg);
        assert!(!dead_rg.active, "FocusRegained Err must fail closed");
        assert!(gm.hud_pill(t_rg).visible && !gm.hud_pill(t_rg).active);
    }

    #[test]
    fn acquire_transport_error_fails_closed() {
        struct RefusingSink;
        impl ModeramenSink for RefusingSink {
            fn send(&mut self, _frame: &WmFrame) -> io::Result<Option<WmReply>> {
                Err(io::Error::new(ErrorKind::ConnectionRefused, "moderamend down"))
            }
        }

        let mut gm = GameModeController::new(Box::new(RefusingSink));
        let t0 = Instant::now();
        let ctx = base_ctx(5);
        assert!(!gm.tick(&ctx, t0).active);
        assert!(!gm.status().active);
        assert!(!gm.hud_pill(t0).visible);
        assert!(!gm.toggle_manual(&ctx, t0 + Duration::from_millis(50)).active);
        assert!(!gm.set_manual(true, &ctx, t0 + Duration::from_millis(100)).active);
    }

    #[test]
    fn moderamen_socket_sink_treats_eof_as_error_and_controller_fails_closed() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("forum-wm-sock-eof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("moderamend-wm.sock");

        let listener = UnixListener::bind(&sock).unwrap();
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let frame = read_frame::<WmFrame, _>(&mut conn).unwrap().unwrap();
            let lease_id = match frame {
                WmFrame::Acquire(r) => r.lease_id,
                _ => panic!("expected Acquire"),
            };
            write_frame(
                &mut conn,
                &WmReply::Granted {
                    lease_id,
                    owner: "alice".into(),
                    jail_name: "app-game".into(),
                    jail_gen: 1,
                },
            )
            .unwrap();
            // Read the next frame (Heartbeat) and close on EOF without replying, then exit listener.
            let _ = read_frame::<WmFrame, _>(&mut conn);
            drop(conn);
            drop(listener);
        });

        let mut gm = GameModeController::new(Box::new(ModeramenSocketSink::new(&sock)));
        let t0 = Instant::now();
        let mut ctx = base_ctx(5);
        ctx.true_fullscreen = false;
        ctx.f6_or_high_cadence = false;
        ctx.pad_claimed = false;

        let st = gm.set_manual(true, &ctx, t0);
        assert!(st.active && st.manual);

        let t_hb = t0 + HEARTBEAT_INTERVAL;
        let dead = gm.tick(&ctx, t_hb);
        assert!(!dead.active, "socket EOF on heartbeat must fail closed");
        assert!(!gm.status().active);
        let pill = gm.hud_pill(t_hb);
        assert!(pill.visible && !pill.active && pill.text == HUD_PILL_OFF_TEXT);

        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

