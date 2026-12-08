//! Game Mode compositor support in `frescod` (`docs/spec/game-mode.md` §§2.3, 7, 9.1, 11).
//!
//! Provides two decoupled primitives:
//! 1. Socket- AND TTL-scoped `KEEP_SCREEN_ON` idle-blanking inhibition leases
//!    on `/var/run/atrium/fresco-gamemode/fresco-gamemode.sock` (auto-reverts on
//!    socket `EOF` or `5–10 s` TTL expiry so `SIGKILL` or `SIGSTOP` of
//!    `moderamend` can never leave display blanking permanently disabled).
//! 2. Read-only active F6 GPU context and slot/frame-cadence activity tracking
//!    for fullscreen auto-detect eligibility (`QueryActivity` /
//!    `OP_WM_GAME_ACTIVITY`), explicitly never keying on `OP_WM_SET_RENDERING`.
//!
//! Framing matches `moderamen::proto`: `[u32 LE len][UTF-8 JSON]`, bounded to
//! `MAX_FRAME_BYTES` (16 KiB) before allocation.

use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Default peer UID allowed to invoke privileged Game Mode controls (`_moderamen`).
pub const DEFAULT_MODERAMEN_UID: u32 = 65059;

extern "C" {
    fn getpeereid(fd: i32, euid: *mut u32, egid: *mut u32) -> i32;
    fn geteuid() -> u32;
}

/// Query the effective peer UID of a connected Unix-domain socket via `getpeereid(2)`.
pub fn peer_euid(stream: &UnixStream) -> Option<u32> {
    let mut euid: u32 = u32::MAX;
    let mut egid: u32 = u32::MAX;
    // SAFETY: `stream.as_raw_fd()` is an open Unix-domain socket descriptor for
    // the duration of this call, and `euid`/`egid` are valid aligned stack pointers.
    let rc = unsafe { getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
    (rc == 0).then_some(euid)
}

fn configured_moderamen_uid() -> u32 {
    std::env::var("FRESCOD_PEER_MODERAMEN_UID")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&uid| uid > 0)
        .unwrap_or(DEFAULT_MODERAMEN_UID)
}

/// Fail-closed peer authorization for `fresco-gamemode.sock`.
///
/// Only UID 0 (`root`) and UID 65059 (`_moderamen`, or `$FRESCOD_PEER_MODERAMEN_UID`)
/// are authorized to acquire `KEEP_SCREEN_ON` leases or query activity on this socket.
/// App jails and `frescod`'s own UID (`65010`) are rejected unless
/// `FRESCOD_GAMEMODE_ALLOW_SELF=1` is explicitly set for local harness testing.
pub fn allowed_peer_uid(uid: u32) -> bool {
    if uid == 0 || uid == configured_moderamen_uid() {
        return true;
    }
    if std::env::var_os("FRESCOD_GAMEMODE_ALLOW_SELF").as_deref() == Some(std::ffi::OsStr::new("1")) {
        // SAFETY: `geteuid()` takes no pointers and always succeeds.
        return uid == unsafe { geteuid() };
    }
    false
}

fn authorize_peer_with<F: FnOnce(u32) -> bool>(
    stream: &mut UnixStream,
    peer_uid: Option<u32>,
    is_allowed: F,
) -> bool {
    if peer_uid.is_some_and(is_allowed) {
        return true;
    }
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let _ = write_frame_bytes(
        stream,
        &FrescodReply::Denied {
            reason: "unauthorized peer uid".into(),
        }
        .to_json_bytes(),
    );
    false
}

/// Default socket path for `moderamend -> frescod` Game Mode leases and
/// read-only activity queries.
pub const DEFAULT_GAMEMODE_SOCKET: &str = "/var/run/atrium/fresco-gamemode/fresco-gamemode.sock";
/// Alternate in-jail socket path if mounted under `/atrium/sockets/`.
pub const JAILED_GAMEMODE_SOCKET: &str = "/atrium/sockets/fresco-gamemode/fresco-gamemode.sock";

/// Maximum accepted inbound/outbound wire frame size in bytes (16 KiB).
pub const MAX_FRAME_BYTES: u32 = 16 * 1024;
/// Minimum accepted lease TTL (1 s).
pub const MIN_TTL_MS: u64 = 1_000;
/// Default lease TTL when `ttl_ms == 0` (8 s, within 5–10 s spec window).
pub const DEFAULT_TTL_MS: u64 = 8_000;
/// Maximum accepted lease TTL (10 s).
pub const MAX_TTL_MS: u64 = 10_000;
/// Maximum simultaneous `KEEP_SCREEN_ON` leases across all connections.
pub const MAX_LEASES: usize = 64;
/// Maximum concurrent Game Mode control socket connections.
pub const MAX_CONNECTIONS: usize = 16;

/// Sliding window for slot/frame cadence measurement.
pub const CADENCE_WINDOW: Duration = Duration::from_secs(1);
/// Minimum frame commits/sec within `CADENCE_WINDOW` to qualify as high-cadence.
pub const HIGH_CADENCE_MIN_FPS: u32 = 15;
/// How long an F6 submit keeps `f6_active` warm after a context closes.
const F6_SUBMIT_HOLD: Duration = Duration::from_secs(3);
const MAX_TRACKED_WINDOWS: usize = 512;
const MAX_TRACKED_UIDS: usize = 256;
const MAX_TIMESTAMPS_PER_WINDOW: usize = 128;

/// Resolve the Game Mode control socket path (`$FRESCOD_GAMEMODE_SOCK` ->
/// `/atrium/sockets/fresco-gamemode/` if mounted -> `/var/run/atrium/fresco-gamemode/`).
pub fn default_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("FRESCOD_GAMEMODE_SOCK") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if Path::new("/atrium/sockets/fresco-gamemode").is_dir() {
        return PathBuf::from(JAILED_GAMEMODE_SOCKET);
    }
    PathBuf::from(DEFAULT_GAMEMODE_SOCKET)
}

/// Wire requests accepted on `fresco-gamemode.sock` (aligned with
/// `moderamen::downstream::FrescodRequest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrescodRequest {
    KeepScreenOn { lease_id: u64, ttl_ms: u64 },
    ReleaseKeepScreenOn { lease_id: u64 },
    QueryActivity,
}

/// Read-only per-window/UID activity entry reported by `QueryActivity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowActivity {
    pub uid: u32,
    pub window_id: u32,
    pub f6_active: bool,
    pub slot_fps: u32,
    pub high_cadence: bool,
}

/// Wire replies emitted on `fresco-gamemode.sock` (aligned with
/// `moderamen::downstream::FrescodReply`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrescodReply {
    LeaseOk { lease_id: u64, expires_in_ms: u64 },
    Released { lease_id: u64 },
    Activity { entries: Vec<WindowActivity> },
    Denied { reason: String },
}

// ── Bounded JSON codec (zero external deps, hostile-input safe) ───────────────

fn skip_ws(b: &[u8], i: &mut usize) {
    while let Some(&c) = b.get(*i) {
        if matches!(c, b' ' | b'\t' | b'\r' | b'\n') {
            *i += 1;
        } else {
            break;
        }
    }
}

fn parse_json_string(b: &[u8], i: &mut usize) -> Result<String, &'static str> {
    if b.get(*i) != Some(&b'"') {
        return Err("expected string");
    }
    *i += 1;
    let mut out = String::new();
    while let Some(&c) = b.get(*i) {
        *i += 1;
        match c {
            b'"' => return Ok(out),
            b'\\' => {
                let esc = *b.get(*i).ok_or("unterminated escape")?;
                *i += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => return Err("unsupported escape"),
                }
            }
            0..=0x1f => return Err("control char in string"),
            _ => {
                // Decode UTF-8 from the slice safely instead of casting raw bytes.
                let start = *i - 1;
                let rest = b.get(start..).ok_or("unexpected end of string")?;
                let s = match std::str::from_utf8(rest) {
                    Ok(s) => s,
                    Err(e) => std::str::from_utf8(
                        rest.get(..e.valid_up_to()).ok_or("invalid utf-8")?,
                    )
                    .map_err(|_| "invalid utf-8")?,
                };
                let ch = s.chars().next().ok_or("invalid utf-8")?;
                out.push(ch);
                *i = start + ch.len_utf8();
            }
        }
        if out.len() > MAX_FRAME_BYTES as usize {
            return Err("string too long");
        }
    }
    Err("unterminated string")
}

fn parse_json_u64(b: &[u8], i: &mut usize) -> Result<u64, &'static str> {
    let start = *i;
    while let Some(&c) = b.get(*i) {
        if c.is_ascii_digit() {
            *i += 1;
        } else {
            break;
        }
    }
    if *i == start {
        return Err("expected unsigned integer");
    }
    let slice = b.get(start..*i).ok_or("invalid int slice")?;
    let s = std::str::from_utf8(slice).map_err(|_| "invalid int")?;
    if s.len() > 1 && s.starts_with('0') {
        return Err("leading zero in json number");
    }
    s.parse::<u64>().map_err(|_| "integer overflow")
}

fn parse_json_bool(b: &[u8], i: &mut usize) -> Result<bool, &'static str> {
    if b.get(*i..*i + 4) == Some(b"true") {
        *i += 4;
        Ok(true)
    } else if b.get(*i..*i + 5) == Some(b"false") {
        *i += 5;
        Ok(false)
    } else {
        Err("expected boolean")
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl FrescodRequest {
    pub fn to_json_bytes(&self) -> Vec<u8> {
        match self {
            Self::KeepScreenOn { lease_id, ttl_ms } => {
                format!(r#"{{"op":"keep_screen_on","lease_id":{lease_id},"ttl_ms":{ttl_ms}}}"#)
                    .into_bytes()
            }
            Self::ReleaseKeepScreenOn { lease_id } => {
                format!(r#"{{"op":"release_keep_screen_on","lease_id":{lease_id}}}"#).into_bytes()
            }
            Self::QueryActivity => br#"{"op":"query_activity"}"#.to_vec(),
        }
    }

    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        let mut i = 0usize;
        skip_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b'{') {
            return Err("expected json object");
        }
        i += 1;
        let mut op: Option<String> = None;
        let mut lease_id: Option<u64> = None;
        let mut ttl_ms: Option<u64> = None;
        let mut first = true;
        loop {
            skip_ws(bytes, &mut i);
            if bytes.get(i) == Some(&b'}') {
                i += 1;
                break;
            }
            if !first {
                if bytes.get(i) != Some(&b',') {
                    return Err("expected comma");
                }
                i += 1;
                skip_ws(bytes, &mut i);
            }
            first = false;
            let key = parse_json_string(bytes, &mut i)?;
            skip_ws(bytes, &mut i);
            if bytes.get(i) != Some(&b':') {
                return Err("expected colon");
            }
            i += 1;
            skip_ws(bytes, &mut i);
            match key.as_str() {
                "op" => {
                    if op.is_some() {
                        return Err("duplicate op");
                    }
                    op = Some(parse_json_string(bytes, &mut i)?);
                }
                "lease_id" => {
                    if lease_id.is_some() {
                        return Err("duplicate lease_id");
                    }
                    lease_id = Some(parse_json_u64(bytes, &mut i)?);
                }
                "ttl_ms" => {
                    if ttl_ms.is_some() {
                        return Err("duplicate ttl_ms");
                    }
                    ttl_ms = Some(parse_json_u64(bytes, &mut i)?);
                }
                _ => return Err("unknown field"),
            }
        }
        skip_ws(bytes, &mut i);
        if i != bytes.len() {
            return Err("trailing bytes after json object");
        }
        match op.as_deref() {
            Some("keep_screen_on") => Ok(Self::KeepScreenOn {
                lease_id: lease_id.ok_or("missing lease_id")?,
                ttl_ms: ttl_ms.ok_or("missing ttl_ms")?,
            }),
            Some("release_keep_screen_on") => {
                if ttl_ms.is_some() {
                    return Err("unexpected ttl_ms");
                }
                Ok(Self::ReleaseKeepScreenOn {
                    lease_id: lease_id.ok_or("missing lease_id")?,
                })
            }
            Some("query_activity") => {
                if lease_id.is_some() || ttl_ms.is_some() {
                    return Err("unexpected field for query_activity");
                }
                Ok(Self::QueryActivity)
            }
            _ => Err("unknown or missing op"),
        }
    }
}

impl FrescodReply {
    pub fn to_json_bytes(&self) -> Vec<u8> {
        match self {
            Self::LeaseOk { lease_id, expires_in_ms } => {
                format!(r#"{{"kind":"lease_ok","lease_id":{lease_id},"expires_in_ms":{expires_in_ms}}}"#)
                    .into_bytes()
            }
            Self::Released { lease_id } => {
                format!(r#"{{"kind":"released","lease_id":{lease_id}}}"#).into_bytes()
            }
            Self::Activity { entries } => {
                let mut out = String::from(r#"{"kind":"activity","entries":["#);
                for (idx, e) in entries.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    out.push_str(&format!(
                        r#"{{"uid":{},"window_id":{},"f6_active":{},"slot_fps":{},"high_cadence":{}}}"#,
                        e.uid, e.window_id, e.f6_active, e.slot_fps, e.high_cadence
                    ));
                }
                out.push_str("]}");
                out.into_bytes()
            }
            Self::Denied { reason } => {
                let escaped = json_escape(reason);
                format!(r#"{{"kind":"denied","reason":{escaped}}}"#).into_bytes()
            }
        }
    }

    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        let mut i = 0usize;
        skip_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b'{') {
            return Err("expected json object");
        }
        i += 1;
        let mut kind: Option<String> = None;
        let mut lease_id: Option<u64> = None;
        let mut expires_in_ms: Option<u64> = None;
        let mut reason: Option<String> = None;
        let mut entries: Option<Vec<WindowActivity>> = None;
        let mut first = true;
        loop {
            skip_ws(bytes, &mut i);
            if bytes.get(i) == Some(&b'}') {
                i += 1;
                break;
            }
            if !first {
                if bytes.get(i) != Some(&b',') {
                    return Err("expected comma");
                }
                i += 1;
                skip_ws(bytes, &mut i);
            }
            first = false;
            let key = parse_json_string(bytes, &mut i)?;
            skip_ws(bytes, &mut i);
            if bytes.get(i) != Some(&b':') {
                return Err("expected colon");
            }
            i += 1;
            skip_ws(bytes, &mut i);
            match key.as_str() {
                "kind" => kind = Some(parse_json_string(bytes, &mut i)?),
                "lease_id" => lease_id = Some(parse_json_u64(bytes, &mut i)?),
                "expires_in_ms" => expires_in_ms = Some(parse_json_u64(bytes, &mut i)?),
                "reason" => reason = Some(parse_json_string(bytes, &mut i)?),
                "entries" => entries = Some(parse_entries_array(bytes, &mut i)?),
                _ => return Err("unknown reply field"),
            }
        }
        skip_ws(bytes, &mut i);
        if i != bytes.len() {
            return Err("trailing bytes");
        }
        match kind.as_deref() {
            Some("lease_ok") => Ok(Self::LeaseOk {
                lease_id: lease_id.ok_or("missing lease_id")?,
                expires_in_ms: expires_in_ms.ok_or("missing expires_in_ms")?,
            }),
            Some("released") => Ok(Self::Released {
                lease_id: lease_id.ok_or("missing lease_id")?,
            }),
            Some("activity") => Ok(Self::Activity {
                entries: entries.ok_or("missing entries")?,
            }),
            Some("denied") => Ok(Self::Denied {
                reason: reason.ok_or("missing reason")?,
            }),
            _ => Err("unknown reply kind"),
        }
    }
}

fn parse_entries_array(bytes: &[u8], i: &mut usize) -> Result<Vec<WindowActivity>, &'static str> {
    if bytes.get(*i) != Some(&b'[') {
        return Err("expected array");
    }
    *i += 1;
    let mut out = Vec::new();
    let mut first = true;
    loop {
        skip_ws(bytes, i);
        if bytes.get(*i) == Some(&b']') {
            *i += 1;
            return Ok(out);
        }
        if !first {
            if bytes.get(*i) != Some(&b',') {
                return Err("expected comma");
            }
            *i += 1;
            skip_ws(bytes, i);
        }
        first = false;
        if out.len() >= MAX_TRACKED_WINDOWS {
            return Err("too many activity entries");
        }
        out.push(parse_entry_obj(bytes, i)?);
    }
}

fn parse_entry_obj(bytes: &[u8], i: &mut usize) -> Result<WindowActivity, &'static str> {
    if bytes.get(*i) != Some(&b'{') {
        return Err("expected object");
    }
    *i += 1;
    let mut uid: Option<u32> = None;
    let mut window_id: Option<u32> = None;
    let mut f6_active: Option<bool> = None;
    let mut slot_fps: Option<u32> = None;
    let mut high_cadence: Option<bool> = None;
    let mut first = true;
    loop {
        skip_ws(bytes, i);
        if bytes.get(*i) == Some(&b'}') {
            *i += 1;
            break;
        }
        if !first {
            if bytes.get(*i) != Some(&b',') {
                return Err("expected comma");
            }
            *i += 1;
            skip_ws(bytes, i);
        }
        first = false;
        let key = parse_json_string(bytes, i)?;
        skip_ws(bytes, i);
        if bytes.get(*i) != Some(&b':') {
            return Err("expected colon");
        }
        *i += 1;
        skip_ws(bytes, i);
        match key.as_str() {
            "uid" => {
                let v = parse_json_u64(bytes, i)?;
                uid = Some(u32::try_from(v).map_err(|_| "uid overflow")?);
            }
            "window_id" => {
                let v = parse_json_u64(bytes, i)?;
                window_id = Some(u32::try_from(v).map_err(|_| "window_id overflow")?);
            }
            "f6_active" => f6_active = Some(parse_json_bool(bytes, i)?),
            "slot_fps" => {
                let v = parse_json_u64(bytes, i)?;
                slot_fps = Some(u32::try_from(v).map_err(|_| "slot_fps overflow")?);
            }
            "high_cadence" => high_cadence = Some(parse_json_bool(bytes, i)?),
            _ => return Err("unknown entry field"),
        }
    }
    Ok(WindowActivity {
        uid: uid.ok_or("missing uid")?,
        window_id: window_id.ok_or("missing window_id")?,
        f6_active: f6_active.ok_or("missing f6_active")?,
        slot_fps: slot_fps.ok_or("missing slot_fps")?,
        high_cadence: high_cadence.ok_or("missing high_cadence")?,
    })
}

/// Read one `[u32 LE len][UTF-8 JSON]` frame, validating length before allocation.
pub fn read_frame_bytes<R: Read>(reader: &mut R, max_bytes: u32) -> io::Result<Option<Vec<u8>>> {
    let mut hdr = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        let Some(slice) = hdr.get_mut(read..) else {
            return Err(io::Error::new(ErrorKind::InvalidData, "header index out of bounds"));
        };
        match reader.read(slice) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(ErrorKind::UnexpectedEof, "truncated frame header"));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_le_bytes(hdr);
    let capped = max_bytes.min(MAX_FRAME_BYTES);
    if len == 0 || len > capped {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame length {len} outside 1..={capped}"),
        ));
    }
    let len_usize = usize::try_from(len)
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "frame length exceeds usize"))?;
    let mut body = vec![0u8; len_usize];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

/// Write one `[u32 LE len][UTF-8 JSON]` frame, refusing oversized payloads.
pub fn write_frame_bytes<W: Write>(writer: &mut W, body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame too large for u32"))?;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("outbound frame length {len} outside 1..={MAX_FRAME_BYTES}"),
        ));
    }
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(body)?;
    writer.flush()
}

// ── KEEP_SCREEN_ON lease manager & idle-blanking inhibition ───────────────────

#[derive(Debug, Clone)]
struct LeaseEntry {
    expires_at: Instant,
}

/// Socket- and TTL-scoped `KEEP_SCREEN_ON` lease manager plus idle-blanking state.
#[derive(Debug)]
pub struct KeepScreenOnState {
    leases: HashMap<(u64, u64), LeaseEntry>,
    idle_timeout: Option<Duration>,
    last_activity: Instant,
    blanked: bool,
}

impl KeepScreenOnState {
    pub fn new(idle_timeout: Option<Duration>, now: Instant) -> Self {
        Self {
            leases: HashMap::new(),
            idle_timeout: idle_timeout.filter(|d| !d.is_zero()),
            last_activity: now,
            blanked: false,
        }
    }

    /// Prune any lease whose TTL has elapsed as of `now`.
    pub fn prune_expired(&mut self, now: Instant) -> usize {
        let before = self.leases.len();
        self.leases.retain(|_, entry| entry.expires_at > now);
        before.saturating_sub(self.leases.len())
    }

    /// Acquire or refresh a socket- AND TTL-scoped `KEEP_SCREEN_ON` lease.
    pub fn acquire_or_refresh(
        &mut self,
        conn_id: u64,
        lease_id: u64,
        ttl_ms: u64,
        now: Instant,
    ) -> FrescodReply {
        self.prune_expired(now);
        if lease_id == 0 {
            return FrescodReply::Denied { reason: "lease_id must be non-zero".into() };
        }
        let key = (conn_id, lease_id);
        if !self.leases.contains_key(&key) && self.leases.len() >= MAX_LEASES {
            return FrescodReply::Denied { reason: "too many active keep-screen-on leases".into() };
        }
        let effective_ms = if ttl_ms == 0 {
            DEFAULT_TTL_MS
        } else {
            ttl_ms.clamp(MIN_TTL_MS, MAX_TTL_MS)
        };
        let expires_at = now + Duration::from_millis(effective_ms);
        self.leases.insert(key, LeaseEntry { expires_at });
        self.blanked = false;
        FrescodReply::LeaseOk { lease_id, expires_in_ms: effective_ms }
    }

    /// Explicitly release a `KEEP_SCREEN_ON` lease held by `conn_id`.
    pub fn release(&mut self, conn_id: u64, lease_id: u64, now: Instant) -> FrescodReply {
        self.prune_expired(now);
        self.leases.remove(&(conn_id, lease_id));
        FrescodReply::Released { lease_id }
    }

    /// Immediately drop every lease owned by `conn_id` on socket `EOF` or error.
    pub fn on_disconnect(&mut self, conn_id: u64) -> usize {
        let before = self.leases.len();
        self.leases.retain(|&(cid, _), _| cid != conn_id);
        before.saturating_sub(self.leases.len())
    }

    /// Whether idle blanking is currently inhibited by at least one live, unexpired lease.
    pub fn is_inhibited(&mut self, now: Instant) -> bool {
        self.prune_expired(now);
        !self.leases.is_empty()
    }

    /// Record real user input activity (unblanks and resets idle timer).
    pub fn note_user_activity(&mut self, now: Instant) {
        self.last_activity = now;
        self.blanked = false;
    }

    /// Evaluate whether the display should currently be idle-blanked.
    ///
    /// Returns `true` when `idle_timeout` is configured and elapsed AND no valid
    /// `KEEP_SCREEN_ON` lease is held.
    pub fn should_blank(&mut self, now: Instant) -> bool {
        if self.is_inhibited(now) {
            self.blanked = false;
            return false;
        }
        if let Some(timeout) = self.idle_timeout {
            if now.saturating_duration_since(self.last_activity) >= timeout {
                self.blanked = true;
                return true;
            }
        }
        self.blanked = false;
        false
    }

    /// Earliest remaining lease TTL (for compositor event-loop wakeups).
    pub fn next_wake(&mut self, now: Instant) -> Option<Duration> {
        self.prune_expired(now);
        let mut soonest = self
            .leases
            .values()
            .map(|e| e.expires_at.saturating_duration_since(now))
            .min();
        if self.leases.is_empty() && !self.blanked {
            if let Some(timeout) = self.idle_timeout {
                let until_blank = (self.last_activity + timeout).saturating_duration_since(now);
                soonest = Some(soonest.map_or(until_blank, |s| s.min(until_blank)));
            }
        }
        soonest
    }

    pub fn has_live_lease_for(&mut self, conn_id: u64, now: Instant) -> bool {
        self.prune_expired(now);
        self.leases.keys().any(|&(cid, _)| cid == conn_id)
    }

    pub fn active_lease_count(&mut self, now: Instant) -> usize {
        self.prune_expired(now);
        self.leases.len()
    }
}

// ── Read-only active F6 + slot-cadence activity tracker ───────────────────────

#[derive(Debug, Default)]
struct F6State {
    contexts: usize,
    last_submit: Option<Instant>,
}

impl F6State {
    fn is_active(&self, now: Instant) -> bool {
        self.contexts > 0
            || self
                .last_submit
                .is_some_and(|t| now.saturating_duration_since(t) <= F6_SUBMIT_HOLD)
    }
}

#[derive(Debug)]
struct WindowCadence {
    uid: u32,
    commits: VecDeque<Instant>,
}

/// Tracks active F6 GPU contexts and real per-window slot/frame commits.
///
/// Never updated from `OP_WM_SET_RENDERING` (per `game-mode.md` §2.3).
#[derive(Debug, Default)]
pub struct RenderActivityTracker {
    f6: HashMap<u32, F6State>,
    windows: HashMap<u32, WindowCadence>,
}

impl RenderActivityTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn note_f6_open(&mut self, uid: u32, now: Instant) {
        if !self.f6.contains_key(&uid) && self.f6.len() >= MAX_TRACKED_UIDS {
            self.prune(now);
            if self.f6.len() >= MAX_TRACKED_UIDS {
                return;
            }
        }
        let st = self.f6.entry(uid).or_default();
        st.contexts = st.contexts.saturating_add(1);
    }

    pub fn note_f6_close(&mut self, uid: u32) {
        if let Some(st) = self.f6.get_mut(&uid) {
            st.contexts = st.contexts.saturating_sub(1);
        }
    }

    pub fn note_f6_submit(&mut self, uid: u32, now: Instant) {
        if !self.f6.contains_key(&uid) && self.f6.len() >= MAX_TRACKED_UIDS {
            return;
        }
        self.f6.entry(uid).or_default().last_submit = Some(now);
    }

    /// Record a genuine frame/slot commit for `(window_id, uid)` at `now`.
    pub fn note_frame_commit(&mut self, window_id: u32, uid: u32, now: Instant) {
        if window_id == 0 {
            return;
        }
        if !self.windows.contains_key(&window_id) && self.windows.len() >= MAX_TRACKED_WINDOWS {
            self.prune(now);
            if self.windows.len() >= MAX_TRACKED_WINDOWS {
                return;
            }
        }
        let entry = self.windows.entry(window_id).or_insert_with(|| WindowCadence {
            uid,
            commits: VecDeque::new(),
        });
        entry.uid = uid;
        while let Some(&front) = entry.commits.front() {
            if now.saturating_duration_since(front) > CADENCE_WINDOW {
                entry.commits.pop_front();
            } else {
                break;
            }
        }
        if entry.commits.len() >= MAX_TIMESTAMPS_PER_WINDOW {
            entry.commits.pop_front();
        }
        entry.commits.push_back(now);
    }

    pub fn note_window_destroyed(&mut self, window_id: u32) {
        self.windows.remove(&window_id);
    }

    fn prune(&mut self, now: Instant) {
        self.windows.retain(|_, w| {
            while let Some(&front) = w.commits.front() {
                if now.saturating_duration_since(front) > CADENCE_WINDOW {
                    w.commits.pop_front();
                } else {
                    break;
                }
            }
            !w.commits.is_empty()
        });
        self.f6.retain(|_, st| st.is_active(now));
    }

    /// Produce a read-only activity snapshot as of `now`.
    pub fn snapshot(&mut self, now: Instant) -> Vec<WindowActivity> {
        self.prune(now);
        let mut out = Vec::new();
        let mut seen_f6_uids = std::collections::HashSet::new();
        for (&window_id, w) in &self.windows {
            let slot_fps = u32::try_from(w.commits.len()).unwrap_or(u32::MAX);
            let f6_active = self.f6.get(&w.uid).is_some_and(|st| st.is_active(now));
            if f6_active {
                seen_f6_uids.insert(w.uid);
            }
            out.push(WindowActivity {
                uid: w.uid,
                window_id,
                f6_active,
                slot_fps,
                high_cadence: slot_fps >= HIGH_CADENCE_MIN_FPS,
            });
        }
        for (&uid, st) in &self.f6 {
            if st.is_active(now) && !seen_f6_uids.contains(&uid) {
                out.push(WindowActivity {
                    uid,
                    window_id: 0,
                    f6_active: true,
                    slot_fps: 0,
                    high_cadence: false,
                });
            }
        }
        out.sort_by_key(|a| (a.uid, a.window_id));
        out
    }
}

// ── Global compositor-wide instances & socket server ──────────────────────────

fn idle_blank_timeout_from_env() -> Option<Duration> {
    std::env::var("FRESCOD_IDLE_BLANK_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
}

fn keep_screen_state() -> &'static Mutex<KeepScreenOnState> {
    static STATE: OnceLock<Mutex<KeepScreenOnState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(KeepScreenOnState::new(idle_blank_timeout_from_env(), Instant::now()))
    })
}

fn activity_state() -> &'static Mutex<RenderActivityTracker> {
    static TRACKER: OnceLock<Mutex<RenderActivityTracker>> = OnceLock::new();
    TRACKER.get_or_init(|| Mutex::new(RenderActivityTracker::new()))
}

static WAKE_CB: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);

fn notify_wake() {
    if let Some(cb) = WAKE_CB.get() {
        cb();
    }
}

pub fn note_f6_open(uid: u32) {
    activity_state().lock().unwrap().note_f6_open(uid, Instant::now());
}

pub fn note_f6_close(uid: u32) {
    activity_state().lock().unwrap().note_f6_close(uid);
}

pub fn note_f6_submit(uid: u32) {
    activity_state().lock().unwrap().note_f6_submit(uid, Instant::now());
}

pub fn note_frame_commit(window_id: u32, uid: u32) {
    activity_state().lock().unwrap().note_frame_commit(window_id, uid, Instant::now());
}

pub fn note_window_destroyed(window_id: u32) {
    activity_state().lock().unwrap().note_window_destroyed(window_id);
}

pub fn activity_snapshot() -> Vec<WindowActivity> {
    activity_state().lock().unwrap().snapshot(Instant::now())
}

pub fn note_user_activity() {
    let mut g = keep_screen_state().lock().unwrap();
    let was_blank = g.blanked;
    g.note_user_activity(Instant::now());
    drop(g);
    if was_blank {
        notify_wake();
    }
}

pub fn is_keep_screen_on() -> bool {
    keep_screen_state().lock().unwrap().is_inhibited(Instant::now())
}

pub fn should_blank() -> bool {
    keep_screen_state().lock().unwrap().should_blank(Instant::now())
}

pub fn next_wake() -> Option<Duration> {
    keep_screen_state().lock().unwrap().next_wake(Instant::now())
}

fn handle_request(
    conn_id: u64,
    req: FrescodRequest,
    keep: &Mutex<KeepScreenOnState>,
    activity: &Mutex<RenderActivityTracker>,
    now: Instant,
) -> (FrescodReply, bool) {
    match req {
        FrescodRequest::KeepScreenOn { lease_id, ttl_ms } => {
            let reply = keep.lock().unwrap().acquire_or_refresh(conn_id, lease_id, ttl_ms, now);
            let ok = matches!(reply, FrescodReply::LeaseOk { .. });
            (reply, ok)
        }
        FrescodRequest::ReleaseKeepScreenOn { lease_id } => {
            let reply = keep.lock().unwrap().release(conn_id, lease_id, now);
            (reply, true)
        }
        FrescodRequest::QueryActivity => {
            let entries = activity.lock().unwrap().snapshot(now);
            (FrescodReply::Activity { entries }, false)
        }
    }
}

fn serve_client(
    mut stream: UnixStream,
    conn_id: u64,
    keep: Arc<Mutex<KeepScreenOnState>>,
    activity: Arc<Mutex<RenderActivityTracker>>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(12)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    loop {
        match read_frame_bytes(&mut stream, MAX_FRAME_BYTES) {
            Ok(None) => break,
            Ok(Some(bytes)) => {
                let (reply, changed) = match FrescodRequest::from_json_bytes(&bytes) {
                    Ok(req) => handle_request(conn_id, req, &keep, &activity, Instant::now()),
                    Err(reason) => (FrescodReply::Denied { reason: reason.into() }, false),
                };
                if write_frame_bytes(&mut stream, &reply.to_json_bytes()).is_err() {
                    break;
                }
                if changed {
                    if let Some(w) = &wake {
                        w();
                    }
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                // After 12 s (> MAX_TTL_MS = 10 s) of silence, close idle/hung
                // connections so they cannot pin MAX_CONNECTIONS slots.
                if !keep.lock().unwrap().has_live_lease_for(conn_id, Instant::now()) {
                    break;
                }
                continue;
            }
            Err(_) => break,
        }
    }
    let dropped = keep.lock().unwrap().on_disconnect(conn_id);
    if dropped > 0 {
        if let Some(w) = &wake {
            w();
        }
    }
}

/// Bind and serve `/var/run/atrium/fresco-gamemode/fresco-gamemode.sock` (or `$FRESCOD_GAMEMODE_SOCK`).
pub fn serve(path: &Path, wake: Option<Box<dyn Fn() + Send + Sync>>) -> io::Result<()> {
    if let Some(cb) = wake {
        let _ = WAKE_CB.set(cb);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666));
    }
    eprintln!("frescod: game-mode socket on {}", path.display());
    std::thread::Builder::new()
        .name("frescod-gamemode".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let puid = peer_euid(&stream);
                if !authorize_peer_with(&mut stream, puid, allowed_peer_uid) {
                    drop(stream);
                    continue;
                }
                let prev = ACTIVE_CONNS.fetch_add(1, Ordering::SeqCst);
                if prev >= MAX_CONNECTIONS {
                    ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
                    drop(stream);
                    continue;
                }
                let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
                std::thread::Builder::new()
                    .name(format!("frescod-gm-{conn_id}"))
                    .spawn(move || {
                        serve_connection_global(stream, conn_id);
                        ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
                    })
                    .ok();
            }
        })?;
    Ok(())
}

fn serve_connection_global(mut stream: UnixStream, conn_id: u64) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(12)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let keep = keep_screen_state();
    let activity = activity_state();
    loop {
        match read_frame_bytes(&mut stream, MAX_FRAME_BYTES) {
            Ok(None) => break,
            Ok(Some(bytes)) => {
                let (reply, changed) = match FrescodRequest::from_json_bytes(&bytes) {
                    Ok(req) => handle_request(conn_id, req, keep, activity, Instant::now()),
                    Err(reason) => (FrescodReply::Denied { reason: reason.into() }, false),
                };
                if write_frame_bytes(&mut stream, &reply.to_json_bytes()).is_err() {
                    break;
                }
                if changed {
                    notify_wake();
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if !keep.lock().unwrap().has_live_lease_for(conn_id, Instant::now()) {
                    break;
                }
                continue;
            }
            Err(_) => break,
        }
    }
    if keep.lock().unwrap().on_disconnect(conn_id) > 0 {
        notify_wake();
    }
}

/// Spawn a test-scoped server using isolated `keep` and `activity` state.
pub fn serve_for_test(
    path: &Path,
    keep: Arc<Mutex<KeepScreenOnState>>,
    activity: Arc<Mutex<RenderActivityTracker>>,
) -> io::Result<()> {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    std::thread::Builder::new()
        .name("frescod-gm-test".into())
        .spawn(move || {
            let mut next = 1u64;
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let cid = next;
                next += 1;
                let k = Arc::clone(&keep);
                let a = Arc::clone(&activity);
                std::thread::spawn(move || serve_client(stream, cid, k, a, None));
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_codec_round_trips_and_rejects_oversized_or_malformed() {
        for req in [
            FrescodRequest::KeepScreenOn { lease_id: 42, ttl_ms: 8000 },
            FrescodRequest::ReleaseKeepScreenOn { lease_id: 42 },
            FrescodRequest::QueryActivity,
        ] {
            let bytes = req.to_json_bytes();
            assert_eq!(FrescodRequest::from_json_bytes(&bytes).unwrap(), req);
        }
        // Reordered fields / whitespace still parse cleanly.
        let reordered = br#" { "ttl_ms" : 5000 , "op" : "keep_screen_on" , "lease_id" : 9 } "#;
        assert_eq!(
            FrescodRequest::from_json_bytes(reordered).unwrap(),
            FrescodRequest::KeepScreenOn { lease_id: 9, ttl_ms: 5000 }
        );
        // Oversized frame header is rejected before allocating.
        let huge = ((MAX_FRAME_BYTES + 1) as u32).to_le_bytes();
        let err = read_frame_bytes(&mut &huge[..], MAX_FRAME_BYTES).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        let zero = 0u32.to_le_bytes();
        assert_eq!(read_frame_bytes(&mut &zero[..], MAX_FRAME_BYTES).unwrap_err().kind(), ErrorKind::InvalidData);
        // Malformed JSON is rejected cleanly.
        assert!(FrescodRequest::from_json_bytes(br#"{"op":"keep_screen_on"}"#).is_err());
        assert!(FrescodRequest::from_json_bytes(br#"{"op":"bogus"}"#).is_err());
        assert!(FrescodRequest::from_json_bytes(br#"{"op":"query_activity"} trailing"#).is_err());

        let rep = FrescodReply::Activity {
            entries: vec![WindowActivity {
                uid: 1001,
                window_id: 7,
                f6_active: true,
                slot_fps: 60,
                high_cadence: true,
            }],
        };
        assert_eq!(FrescodReply::from_json_bytes(&rep.to_json_bytes()).unwrap(), rep);
    }

    #[test]
    fn keep_screen_on_reverts_on_ttl_expiry_and_disconnect_eof() {
        let t0 = Instant::now();
        let mut st = KeepScreenOnState::new(Some(Duration::from_secs(60)), t0);
        // Already idle for 90 s -> blanking would fire without lease.
        let t_idle = t0 + Duration::from_secs(90);
        assert!(st.should_blank(t_idle));

        // Acquire lease (TTL clamped to 5..=10 s range: 6000 ms).
        let r = st.acquire_or_refresh(1, 100, 6_000, t_idle);
        assert_eq!(r, FrescodReply::LeaseOk { lease_id: 100, expires_in_ms: 6_000 });
        assert!(st.is_inhibited(t_idle));
        assert!(!st.should_blank(t_idle), "KEEP_SCREEN_ON inhibits blanking");

        // Still inhibited at +5 s; expires and auto-reverts at +6 s (SIGSTOP/live-hang).
        assert!(!st.should_blank(t_idle + Duration::from_secs(5)));
        assert!(st.should_blank(t_idle + Duration::from_secs(6)), "TTL expiry auto-reverts blanking");

        // Re-acquire and verify socket EOF (`on_disconnect`) reverts immediately.
        st.acquire_or_refresh(2, 200, 10_000, t_idle + Duration::from_secs(6));
        assert!(!st.should_blank(t_idle + Duration::from_secs(7)));
        assert_eq!(st.on_disconnect(2), 1);
        assert!(st.should_blank(t_idle + Duration::from_secs(7)), "EOF immediately reverts blanking");
    }

    #[test]
    fn keep_screen_on_socket_reverts_on_real_unix_eof() {
        let now = Instant::now();
        let keep = Arc::new(Mutex::new(KeepScreenOnState::new(
            Some(Duration::from_millis(10)),
            now - Duration::from_secs(10),
        )));
        let activity = Arc::new(Mutex::new(RenderActivityTracker::new()));
        activity.lock().unwrap().note_f6_open(1001, now);
        for _ in 0..20 {
            activity.lock().unwrap().note_frame_commit(7, 1001, now);
        }
        let (server, mut client) = UnixStream::pair().unwrap();
        let keep_srv = Arc::clone(&keep);
        let act_srv = Arc::clone(&activity);
        let handle = std::thread::spawn(move || {
            serve_client(server, 1, keep_srv, act_srv, None);
        });

        let req = FrescodRequest::KeepScreenOn { lease_id: 77, ttl_ms: 8_000 };
        write_frame_bytes(&mut client, &req.to_json_bytes()).unwrap();
        let resp = read_frame_bytes(&mut client, MAX_FRAME_BYTES).unwrap().unwrap();
        assert_eq!(
            FrescodReply::from_json_bytes(&resp).unwrap(),
            FrescodReply::LeaseOk { lease_id: 77, expires_in_ms: 8_000 }
        );
        assert!(keep.lock().unwrap().is_inhibited(Instant::now()));

        // Query activity over the real socket.
        write_frame_bytes(&mut client, &FrescodRequest::QueryActivity.to_json_bytes()).unwrap();
        let act_bytes = read_frame_bytes(&mut client, MAX_FRAME_BYTES).unwrap().unwrap();
        let FrescodReply::Activity { entries } = FrescodReply::from_json_bytes(&act_bytes).unwrap() else {
            panic!("expected Activity reply");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!((entries[0].uid, entries[0].window_id, entries[0].f6_active, entries[0].high_cadence), (1001, 7, true, true));

        // Drop client (EOF) -> server cleans up lease immediately.
        drop(client);
        handle.join().unwrap();
        assert!(!keep.lock().unwrap().is_inhibited(Instant::now()), "EOF must drop KEEP_SCREEN_ON lease");
        assert!(keep.lock().unwrap().should_blank(Instant::now()), "blanking must resume after EOF");
    }

    #[test]
    fn activity_tracker_separates_f6_and_slot_cadence_from_wm_rendering() {
        let t0 = Instant::now();
        let mut tr = RenderActivityTracker::new();
        // Low-cadence window (2 fps) with no F6 context is NOT high_cadence / f6_active.
        tr.note_frame_commit(1, 50001, t0);
        tr.note_frame_commit(1, 50001, t0 + Duration::from_millis(400));
        // High-cadence window (30 commits in 500 ms) + active F6 context.
        tr.note_f6_open(50002, t0);
        tr.note_f6_submit(50002, t0 + Duration::from_millis(100));
        for i in 0..20 {
            tr.note_frame_commit(2, 50002, t0 + Duration::from_millis(i * 20));
        }
        let snap = tr.snapshot(t0 + Duration::from_millis(500));
        let w1 = snap.iter().find(|e| e.window_id == 1).unwrap();
        let w2 = snap.iter().find(|e| e.window_id == 2).unwrap();
        assert!(!w1.f6_active && !w1.high_cadence && w1.slot_fps == 2);
        assert!(w2.f6_active && w2.high_cadence && w2.slot_fps == 20);
        // Window destruction drops cadence immediately.
        tr.note_window_destroyed(2);
        let snap2 = tr.snapshot(t0 + Duration::from_millis(500));
        assert!(!snap2.iter().any(|e| e.window_id == 2));
    }

    #[test]
    fn keep_screen_on_clamps_ttl_enforces_bounds_and_handles_multiple_leases() {
        let t0 = Instant::now();
        let mut st = KeepScreenOnState::new(Some(Duration::from_secs(30)), t0);
        // lease_id 0 denied.
        assert!(matches!(
            st.acquire_or_refresh(1, 0, 5000, t0),
            FrescodReply::Denied { .. }
        ));
        // TTL clamping: 0 -> 8000, 100 -> 1000, 99_999 -> 10_000.
        assert_eq!(
            st.acquire_or_refresh(1, 1, 0, t0),
            FrescodReply::LeaseOk { lease_id: 1, expires_in_ms: DEFAULT_TTL_MS }
        );
        assert_eq!(
            st.acquire_or_refresh(1, 2, 100, t0),
            FrescodReply::LeaseOk { lease_id: 2, expires_in_ms: MIN_TTL_MS }
        );
        assert_eq!(
            st.acquire_or_refresh(2, 3, 99_999, t0),
            FrescodReply::LeaseOk { lease_id: 3, expires_in_ms: MAX_TTL_MS }
        );
        // Disconnecting conn 1 leaves conn 2's lease active.
        assert_eq!(st.on_disconnect(1), 2);
        assert!(st.is_inhibited(t0 + Duration::from_secs(9)));
        assert!(!st.is_inhibited(t0 + Duration::from_secs(10)));
        // User activity resets blanking.
        let t_idle = t0 + Duration::from_secs(60);
        assert!(st.should_blank(t_idle));
        st.note_user_activity(t_idle);
        assert!(!st.should_blank(t_idle));
    }

    #[test]
    fn peer_uid_auth_only_allows_moderamen_and_root_and_denies_others() {
        assert!(allowed_peer_uid(DEFAULT_MODERAMEN_UID));
        assert!(allowed_peer_uid(0));
        assert!(!allowed_peer_uid(50001));
        assert!(!allowed_peer_uid(65010)); // _frescod self is rejected by default

        let (mut srv, mut cli) = UnixStream::pair().unwrap();
        assert!(!authorize_peer_with(&mut srv, Some(50001), allowed_peer_uid));
        drop(srv);
        let bytes = read_frame_bytes(&mut cli, MAX_FRAME_BYTES).unwrap().unwrap();
        assert_eq!(
            FrescodReply::from_json_bytes(&bytes).unwrap(),
            FrescodReply::Denied {
                reason: "unauthorized peer uid".into()
            }
        );

        let (mut srv_missing, mut cli_missing) = UnixStream::pair().unwrap();
        assert!(!authorize_peer_with(&mut srv_missing, None, allowed_peer_uid));
        drop(srv_missing);
        let bytes = read_frame_bytes(&mut cli_missing, MAX_FRAME_BYTES).unwrap().unwrap();
        assert!(matches!(
            FrescodReply::from_json_bytes(&bytes).unwrap(),
            FrescodReply::Denied { .. }
        ));
    }
}
