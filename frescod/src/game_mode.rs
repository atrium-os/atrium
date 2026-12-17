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
/// Maximum UIDs permitted in `u1_uids` or `worker_uids` per GPU priority lease
/// (aligned with `moderamen::proto::MAX_COMPANIONS_PER_LEASE` / `MAX_WORKERS_PER_LEASE`).
pub const MAX_UIDS_PER_TIER: usize = 64;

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
    SetGpuPriority {
        lease_id: u64,
        u0_uid: u32,
        u1_uids: Vec<u32>,
        worker_uids: Vec<u32>,
        ttl_ms: u64,
    },
    ClearGpuPriority { lease_id: u64 },
    EvictBackgroundVram { max_priority: u32, target_bytes: u64 },
    /// Explicitly blank/power-off or wake displays (D3: lock-grace / lid close).
    SetDisplayBlank { blank: bool },
    /// Query compositor user-input idle duration and blanked state.
    QueryIdleMs,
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
    GpuPriorityOk { lease_id: u64, expires_in_ms: u64, updated_queues: u32 },
    VramEvicted { freed_bytes: u64, evicted_bos: u32, suspended_queues: u32 },
    DisplayBlankOk { blank: bool },
    IdleMs { idle_ms: u64, blanked: bool },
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

const MAX_UID_LIST: usize = MAX_UIDS_PER_TIER;

fn format_u32_array(vals: &[u32]) -> String {
    let mut s = String::from("[");
    for (idx, v) in vals.iter().enumerate() {
        if idx > 0 {
            s.push(',');
        }
        s.push_str(&v.to_string());
    }
    s.push(']');
    s
}

fn parse_u32_array(bytes: &[u8], i: &mut usize) -> Result<Vec<u32>, &'static str> {
    if bytes.get(*i) != Some(&b'[') {
        return Err("expected u32 array");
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
                return Err("expected comma in u32 array");
            }
            *i += 1;
            skip_ws(bytes, i);
        }
        first = false;
        if out.len() >= MAX_UID_LIST {
            return Err("uid array exceeds MAX_UID_LIST");
        }
        let v = parse_json_u64(bytes, i)?;
        out.push(u32::try_from(v).map_err(|_| "uid overflow")?);
    }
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
            Self::SetGpuPriority {
                lease_id,
                u0_uid,
                u1_uids,
                worker_uids,
                ttl_ms,
            } => format!(
                r#"{{"op":"set_gpu_priority","lease_id":{lease_id},"u0_uid":{u0_uid},"u1_uids":{},"worker_uids":{},"ttl_ms":{ttl_ms}}}"#,
                format_u32_array(u1_uids),
                format_u32_array(worker_uids),
            )
            .into_bytes(),
            Self::ClearGpuPriority { lease_id } => {
                format!(r#"{{"op":"clear_gpu_priority","lease_id":{lease_id}}}"#).into_bytes()
            }
            Self::EvictBackgroundVram {
                max_priority,
                target_bytes,
            } => format!(
                r#"{{"op":"evict_background_vram","max_priority":{max_priority},"target_bytes":{target_bytes}}}"#
            )
            .into_bytes(),
            Self::SetDisplayBlank { blank } => {
                format!(r#"{{"op":"set_display_blank","blank":{blank}}}"#).into_bytes()
            }
            Self::QueryIdleMs => br#"{"op":"query_idle_ms"}"#.to_vec(),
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
        let mut u0_uid: Option<u32> = None;
        let mut u1_uids: Option<Vec<u32>> = None;
        let mut worker_uids: Option<Vec<u32>> = None;
        let mut max_priority: Option<u32> = None;
        let mut target_bytes: Option<u64> = None;
        let mut blank: Option<bool> = None;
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
                "u0_uid" => {
                    if u0_uid.is_some() {
                        return Err("duplicate u0_uid");
                    }
                    let v = parse_json_u64(bytes, &mut i)?;
                    u0_uid = Some(u32::try_from(v).map_err(|_| "u0_uid overflow")?);
                }
                "u1_uids" => {
                    if u1_uids.is_some() {
                        return Err("duplicate u1_uids");
                    }
                    u1_uids = Some(parse_u32_array(bytes, &mut i)?);
                }
                "worker_uids" => {
                    if worker_uids.is_some() {
                        return Err("duplicate worker_uids");
                    }
                    worker_uids = Some(parse_u32_array(bytes, &mut i)?);
                }
                "max_priority" => {
                    if max_priority.is_some() {
                        return Err("duplicate max_priority");
                    }
                    let v = parse_json_u64(bytes, &mut i)?;
                    max_priority = Some(u32::try_from(v).map_err(|_| "max_priority overflow")?);
                }
                "target_bytes" => {
                    if target_bytes.is_some() {
                        return Err("duplicate target_bytes");
                    }
                    target_bytes = Some(parse_json_u64(bytes, &mut i)?);
                }
                "blank" => {
                    if blank.is_some() {
                        return Err("duplicate blank");
                    }
                    blank = Some(parse_json_bool(bytes, &mut i)?);
                }
                _ => return Err("unknown field"),
            }
        }
        skip_ws(bytes, &mut i);
        if i != bytes.len() {
            return Err("trailing bytes after json object");
        }
        match op.as_deref() {
            Some("keep_screen_on") => {
                if u0_uid.is_some() || u1_uids.is_some() || worker_uids.is_some() || max_priority.is_some() || target_bytes.is_some() || blank.is_some() {
                    return Err("unexpected field");
                }
                Ok(Self::KeepScreenOn {
                    lease_id: lease_id.ok_or("missing lease_id")?,
                    ttl_ms: ttl_ms.ok_or("missing ttl_ms")?,
                })
            }
            Some("release_keep_screen_on") => {
                if ttl_ms.is_some() || u0_uid.is_some() || u1_uids.is_some() || worker_uids.is_some() || max_priority.is_some() || target_bytes.is_some() || blank.is_some() {
                    return Err("unexpected field");
                }
                Ok(Self::ReleaseKeepScreenOn {
                    lease_id: lease_id.ok_or("missing lease_id")?,
                })
            }
            Some("query_activity") => {
                if lease_id.is_some() || ttl_ms.is_some() || u0_uid.is_some() || u1_uids.is_some() || worker_uids.is_some() || max_priority.is_some() || target_bytes.is_some() || blank.is_some() {
                    return Err("unexpected field for query_activity");
                }
                Ok(Self::QueryActivity)
            }
            Some("set_gpu_priority") => {
                if max_priority.is_some() || target_bytes.is_some() || blank.is_some() {
                    return Err("unexpected field");
                }
                Ok(Self::SetGpuPriority {
                    lease_id: lease_id.ok_or("missing lease_id")?,
                    u0_uid: u0_uid.ok_or("missing u0_uid")?,
                    u1_uids: u1_uids.unwrap_or_default(),
                    worker_uids: worker_uids.unwrap_or_default(),
                    ttl_ms: ttl_ms.unwrap_or(0),
                })
            }
            Some("clear_gpu_priority") => {
                if ttl_ms.is_some() || u0_uid.is_some() || u1_uids.is_some() || worker_uids.is_some() || max_priority.is_some() || target_bytes.is_some() || blank.is_some() {
                    return Err("unexpected field");
                }
                Ok(Self::ClearGpuPriority {
                    lease_id: lease_id.ok_or("missing lease_id")?,
                })
            }
            Some("evict_background_vram") => {
                if lease_id.is_some() || ttl_ms.is_some() || u0_uid.is_some() || u1_uids.is_some() || worker_uids.is_some() || blank.is_some() {
                    return Err("unexpected field");
                }
                Ok(Self::EvictBackgroundVram {
                    max_priority: max_priority.ok_or("missing max_priority")?,
                    target_bytes: target_bytes.ok_or("missing target_bytes")?,
                })
            }
            Some("set_display_blank") => {
                if lease_id.is_some() || ttl_ms.is_some() || u0_uid.is_some() || u1_uids.is_some() || worker_uids.is_some() || max_priority.is_some() || target_bytes.is_some() {
                    return Err("unexpected field");
                }
                Ok(Self::SetDisplayBlank {
                    blank: blank.ok_or("missing blank")?,
                })
            }
            Some("query_idle_ms") => {
                if lease_id.is_some() || ttl_ms.is_some() || u0_uid.is_some() || u1_uids.is_some() || worker_uids.is_some() || max_priority.is_some() || target_bytes.is_some() || blank.is_some() {
                    return Err("unexpected field");
                }
                Ok(Self::QueryIdleMs)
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
            Self::GpuPriorityOk {
                lease_id,
                expires_in_ms,
                updated_queues,
            } => format!(
                r#"{{"kind":"gpu_priority_ok","lease_id":{lease_id},"expires_in_ms":{expires_in_ms},"updated_queues":{updated_queues}}}"#
            )
            .into_bytes(),
            Self::VramEvicted {
                freed_bytes,
                evicted_bos,
                suspended_queues,
            } => format!(
                r#"{{"kind":"vram_evicted","freed_bytes":{freed_bytes},"evicted_bos":{evicted_bos},"suspended_queues":{suspended_queues}}}"#
            )
            .into_bytes(),
            Self::DisplayBlankOk { blank } => {
                format!(r#"{{"kind":"display_blank_ok","blank":{blank}}}"#).into_bytes()
            }
            Self::IdleMs { idle_ms, blanked } => {
                format!(r#"{{"kind":"idle_ms","idle_ms":{idle_ms},"blanked":{blanked}}}"#).into_bytes()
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
        let mut updated_queues: Option<u32> = None;
        let mut freed_bytes: Option<u64> = None;
        let mut evicted_bos: Option<u32> = None;
        let mut suspended_queues: Option<u32> = None;
        let mut blank: Option<bool> = None;
        let mut idle_ms: Option<u64> = None;
        let mut blanked: Option<bool> = None;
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
                "updated_queues" => {
                    let v = parse_json_u64(bytes, &mut i)?;
                    updated_queues = Some(u32::try_from(v).map_err(|_| "updated_queues overflow")?);
                }
                "freed_bytes" => freed_bytes = Some(parse_json_u64(bytes, &mut i)?),
                "evicted_bos" => {
                    let v = parse_json_u64(bytes, &mut i)?;
                    evicted_bos = Some(u32::try_from(v).map_err(|_| "evicted_bos overflow")?);
                }
                "suspended_queues" => {
                    let v = parse_json_u64(bytes, &mut i)?;
                    suspended_queues =
                        Some(u32::try_from(v).map_err(|_| "suspended_queues overflow")?);
                }
                "blank" => blank = Some(parse_json_bool(bytes, &mut i)?),
                "idle_ms" => idle_ms = Some(parse_json_u64(bytes, &mut i)?),
                "blanked" => blanked = Some(parse_json_bool(bytes, &mut i)?),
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
            Some("gpu_priority_ok") => Ok(Self::GpuPriorityOk {
                lease_id: lease_id.ok_or("missing lease_id")?,
                expires_in_ms: expires_in_ms.ok_or("missing expires_in_ms")?,
                updated_queues: updated_queues.ok_or("missing updated_queues")?,
            }),
            Some("vram_evicted") => Ok(Self::VramEvicted {
                freed_bytes: freed_bytes.ok_or("missing freed_bytes")?,
                evicted_bos: evicted_bos.ok_or("missing evicted_bos")?,
                suspended_queues: suspended_queues.ok_or("missing suspended_queues")?,
            }),
            Some("display_blank_ok") => Ok(Self::DisplayBlankOk {
                blank: blank.ok_or("missing blank")?,
            }),
            Some("idle_ms") => Ok(Self::IdleMs {
                idle_ms: idle_ms.ok_or("missing idle_ms")?,
                blanked: blanked.ok_or("missing blanked")?,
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
            Err(e) if read > 0 && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "partial frame header timed out",
                ));
            }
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
    reader.read_exact(&mut body).map_err(|e| {
        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
            io::Error::new(ErrorKind::UnexpectedEof, "partial frame body timed out")
        } else {
            e
        }
    })?;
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
    forced_blank: bool,
    resume_gen: u64,
}

impl KeepScreenOnState {
    pub fn new(idle_timeout: Option<Duration>, now: Instant) -> Self {
        Self {
            leases: HashMap::new(),
            idle_timeout: idle_timeout.filter(|d| !d.is_zero()),
            last_activity: now,
            blanked: false,
            forced_blank: false,
            resume_gen: 0,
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
        self.forced_blank = false;
        self.blanked = false;
    }

    /// Explicitly force display blanking (`COMMIT_OFF`) or wake (`moderamend` D3).
    pub fn set_forced_blank(&mut self, blank: bool, now: Instant) {
        self.forced_blank = blank;
        self.blanked = blank;
        if !blank {
            self.last_activity = now;
            self.resume_gen = self.resume_gen.wrapping_add(1);
        }
    }

    /// Monotonic counter bumped on explicit `SetDisplayBlank { blank: false }` wake/resume.
    pub fn resume_generation(&self) -> u64 {
        self.resume_gen
    }

    /// Elapsed milliseconds since last real user input activity.
    pub fn idle_ms(&self, now: Instant) -> u64 {
        u64::try_from(now.saturating_duration_since(self.last_activity).as_millis())
            .unwrap_or(u64::MAX)
    }

    /// Evaluate whether the display should currently be idle-blanked.
    ///
    /// Returns `true` when explicitly blanked (`forced_blank`), OR when
    /// `idle_timeout` is configured and elapsed AND no valid `KEEP_SCREEN_ON`
    /// lease is held.
    pub fn should_blank(&mut self, now: Instant) -> bool {
        if self.forced_blank {
            self.blanked = true;
            return true;
        }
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

// ── Phase 3 GPU arbitration (`uid -> QueueHandles`, `/dev/atrium-gpu0sched`) & direct scanout ──

/// Scoped GPU scheduler/power control device unhidden in `atrium_display=23`.
pub const DEFAULT_GPU_SCHED_DEV: &str = "/dev/atrium-gpu0sched";

pub const GPU_PRIO_LOW: u32 = 0;
pub const GPU_PRIO_NORMAL: u32 = 1;
pub const GPU_PRIO_HIGH: u32 = 2;
pub const GPU_PRIO_CRITICAL: u32 = 3;

pub const GPU_WEIGHT_U0: u64 = 4096;
pub const GPU_WEIGHT_U1: u64 = 1024;
pub const GPU_WEIGHT_U2: u64 = 64;
pub const GPU_WEIGHT_COMPOSITOR: u64 = 8192;

pub const GPU_SCHED_OP_SET_WEIGHT: u32 = 1;
pub const GPU_SCHED_OP_SET_PRIORITY: u32 = 2;
pub const GPU_SCHED_OP_DEADLINE_WINDOW: u32 = 3;
pub const GPU_SCHED_OP_WATCHDOG: u32 = 4;

const ATRIUM_GPU_IOC_SCHED_V2: u64 =
    0x8000_0000u64 | (24u64 << 16) | ((b'A' as u64) << 8) | 91;
const ATRIUM_GPU_IOC_RESP_LEASE: u64 =
    0x8000_0000u64 | (16u64 << 16) | ((b'A' as u64) << 8) | 94;
const ATRIUM_GPU_IOC_VRAM_EVICT: u64 =
    0xC000_0000u64 | (32u64 << 16) | ((b'A' as u64) << 8) | 95;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct AtriumGpuSchedCtl {
    struct_size: u32,
    op: u32,
    target_fd: i32,
    _pad: u32,
    value: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct AtriumGpuRespLease {
    struct_size: u32,
    flags: u32,
    ttl_ms: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct AtriumGpuVramEvict {
    struct_size: u32,
    max_priority: u32,
    target_bytes: u64,
    out_freed_bytes: u64,
    out_evicted_bos: u32,
    out_suspended_queues: u32,
}

extern "C" {
    fn open(path: *const std::ffi::c_char, oflag: i32, ...) -> i32;
    fn close(fd: i32) -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

/// Live GPU queue/VM handles registered per UID (`frescod/src/gpu_app.rs` & `render_backend.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueHandles {
    pub vm_fd: i32,
    pub queue_fd: Option<i32>,
    pub engine: u32,
    /// Gap 7: ONLY `frescod`'s own final composite queue may hold `true` (`GPU_PRIO_CRITICAL`).
    pub is_compositor: bool,
}

/// Abstract `/dev/atrium-gpu0sched` driver backend (real cdev or host test mock).
pub trait GpuSchedBackend: Send + Sync {
    fn set_priority(&mut self, queue_fd: i32, prio: u32) -> io::Result<()>;
    fn set_weight(&mut self, target_fd: i32, weight: u64) -> io::Result<()>;
    fn acquire_resp_lease(&mut self, ttl_ms: u32) -> io::Result<()>;
    fn release_resp_lease(&mut self) -> io::Result<()>;
    fn evict_vram(&mut self, max_priority: u32, target_bytes: u64) -> io::Result<(u64, u32, u32)>;
}

/// Real `/dev/atrium-gpu0sched` `cdevpriv` client (`atrium_display=23`).
pub struct DevGpuSched {
    path: PathBuf,
    fd: Option<i32>,
}

#[cfg(target_os = "freebsd")]
const O_RDWR_CLOEXEC: i32 = 0x0002 | 0x0010_0000;
#[cfg(target_os = "macos")]
const O_RDWR_CLOEXEC: i32 = 0x0002 | 0x0100_0000;
#[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
const O_RDWR_CLOEXEC: i32 = 0x0002 | 0x0008_0000;

impl DevGpuSched {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            fd: None,
        }
    }

    fn ensure_open(&mut self) -> io::Result<i32> {
        if let Some(fd) = self.fd {
            return Ok(fd);
        }
        let Ok(cstr) = std::ffi::CString::new(self.path.to_string_lossy().as_bytes()) else {
            return Err(io::Error::new(ErrorKind::InvalidInput, "nul in gpu sched path"));
        };
        // SAFETY: `cstr` is a valid NUL-terminated path; opens read-write with `O_CLOEXEC`.
        let fd = unsafe { open(cstr.as_ptr(), O_RDWR_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        self.fd = Some(fd);
        Ok(fd)
    }

    fn close_fd(&mut self) {
        if let Some(fd) = self.fd.take() {
            // SAFETY: `fd` was opened by `ensure_open` and has not been closed yet.
            unsafe {
                close(fd);
            }
        }
    }
}

impl Drop for DevGpuSched {
    fn drop(&mut self) {
        self.close_fd();
    }
}

impl GpuSchedBackend for DevGpuSched {
    fn set_priority(&mut self, queue_fd: i32, prio: u32) -> io::Result<()> {
        let fd = self.ensure_open()?;
        let mut ctl = AtriumGpuSchedCtl {
            struct_size: std::mem::size_of::<AtriumGpuSchedCtl>() as u32,
            op: GPU_SCHED_OP_SET_PRIORITY,
            target_fd: queue_fd,
            _pad: 0,
            value: u64::from(prio),
        };
        // SAFETY: `fd` is an open `/dev/atrium-gpu0sched` descriptor and `ctl` matches `ATRIUM_GPU_IOC_SCHED_V2`.
        let rc = unsafe { ioctl(fd, ATRIUM_GPU_IOC_SCHED_V2, &mut ctl) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn set_weight(&mut self, target_fd: i32, weight: u64) -> io::Result<()> {
        let fd = self.ensure_open()?;
        let mut ctl = AtriumGpuSchedCtl {
            struct_size: std::mem::size_of::<AtriumGpuSchedCtl>() as u32,
            op: GPU_SCHED_OP_SET_WEIGHT,
            target_fd,
            _pad: 0,
            value: weight,
        };
        // SAFETY: `fd` is open and `ctl` matches `ATRIUM_GPU_IOC_SCHED_V2`.
        let rc = unsafe { ioctl(fd, ATRIUM_GPU_IOC_SCHED_V2, &mut ctl) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn acquire_resp_lease(&mut self, ttl_ms: u32) -> io::Result<()> {
        let fd = self.ensure_open()?;
        let mut req = AtriumGpuRespLease {
            struct_size: std::mem::size_of::<AtriumGpuRespLease>() as u32,
            flags: 0,
            ttl_ms,
            _pad: 0,
        };
        // SAFETY: `fd` is open and `req` matches `ATRIUM_GPU_IOC_RESP_LEASE`.
        let rc = unsafe { ioctl(fd, ATRIUM_GPU_IOC_RESP_LEASE, &mut req) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn release_resp_lease(&mut self) -> io::Result<()> {
        let Some(fd) = self.fd else {
            return Ok(());
        };
        let mut req = AtriumGpuRespLease {
            struct_size: std::mem::size_of::<AtriumGpuRespLease>() as u32,
            flags: 1,
            ttl_ms: 0,
            _pad: 0,
        };
        // SAFETY: `fd` is open and `req` matches `ATRIUM_GPU_IOC_RESP_LEASE`.
        let rc = unsafe { ioctl(fd, ATRIUM_GPU_IOC_RESP_LEASE, &mut req) };
        self.close_fd();
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn evict_vram(&mut self, max_priority: u32, target_bytes: u64) -> io::Result<(u64, u32, u32)> {
        let fd = self.ensure_open()?;
        let mut req = AtriumGpuVramEvict {
            struct_size: std::mem::size_of::<AtriumGpuVramEvict>() as u32,
            max_priority,
            target_bytes,
            out_freed_bytes: 0,
            out_evicted_bos: 0,
            out_suspended_queues: 0,
        };
        // SAFETY: `fd` is open and `req` matches `ATRIUM_GPU_IOC_VRAM_EVICT`.
        let rc = unsafe { ioctl(fd, ATRIUM_GPU_IOC_VRAM_EVICT, &mut req) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok((
                req.out_freed_bytes,
                req.out_evicted_bos,
                req.out_suspended_queues,
            ))
        }
    }
}

#[derive(Debug, Clone)]
struct GpuLease {
    u0_uid: u32,
    u1_uids: Vec<u32>,
    worker_uids: Vec<u32>,
    expires_at: Instant,
}

/// Live `uid -> QueueHandles` registry + `SetGpuPriority` lease controller.
///
/// Enforces Gap 7: non-compositor app queues never exceed `GPU_PRIO_HIGH (2)`;
/// `GPU_PRIO_CRITICAL (3)` stays strictly reserved for `frescod`'s own composite pass.
pub struct GpuPriorityState {
    next_ctx_id: u64,
    /// `ctx_id -> (uid, handles)`
    queues: HashMap<u64, (u32, QueueHandles)>,
    /// Active `(conn_id, lease_id) -> GpuLease`
    leases: HashMap<(u64, u64), GpuLease>,
    backend: Box<dyn GpuSchedBackend>,
    lease_held: bool,
}

impl GpuPriorityState {
    pub fn new(backend: Box<dyn GpuSchedBackend>) -> Self {
        Self {
            next_ctx_id: 1,
            queues: HashMap::new(),
            leases: HashMap::new(),
            backend,
            lease_held: false,
        }
    }

    /// Register a non-compositor app GPU context/queue (`is_compositor` forced false per Gap 7).
    pub fn register_app_context(&mut self, uid: u32, mut handles: QueueHandles) -> u64 {
        handles.is_compositor = false;
        let id = self.next_ctx_id;
        self.next_ctx_id = self.next_ctx_id.wrapping_add(1).max(1);
        if self.queues.len() < MAX_TRACKED_UIDS * 8 {
            self.queues.insert(id, (uid, handles));
        }
        id
    }

    /// Register `frescod`'s final composite queue (`GPU_PRIO_CRITICAL` exclusive).
    pub fn register_compositor_queue(&mut self, mut handles: QueueHandles) -> u64 {
        handles.is_compositor = true;
        let id = self.next_ctx_id;
        self.next_ctx_id = self.next_ctx_id.wrapping_add(1).max(1);
        self.queues.insert(id, (0, handles));
        let _ = self.apply_handle_policy(&handles, GPU_PRIO_CRITICAL, GPU_WEIGHT_COMPOSITOR);
        id
    }

    pub fn unregister_context(&mut self, ctx_id: u64) {
        self.queues.remove(&ctx_id);
    }

    pub fn registered_for_uid(&self, uid: u32) -> Vec<QueueHandles> {
        self.queues
            .values()
            .filter(|(u, h)| *u == uid && !h.is_compositor)
            .map(|(_, h)| *h)
            .collect()
    }

    fn apply_handle_policy(&mut self, h: &QueueHandles, req_prio: u32, weight: u64) -> bool {
        // Gap 7: never elevate any app/scene VM queue to CRITICAL.
        let prio = if h.is_compositor {
            GPU_PRIO_CRITICAL
        } else {
            req_prio.min(GPU_PRIO_HIGH)
        };
        let mut applied = false;
        if let Some(qfd) = h.queue_fd {
            if self.backend.set_priority(qfd, prio).is_ok() {
                applied = true;
            }
            if self.backend.set_weight(qfd, weight).is_ok() {
                applied = true;
            }
        }
        if h.vm_fd >= 0 && self.backend.set_weight(h.vm_fd, weight).is_ok() {
            applied = true;
        }
        applied
    }

    fn reconcile_priorities(&mut self, now: Instant) -> u32 {
        self.leases.retain(|_, l| l.expires_at > now);
        let entries: Vec<(u64, u32, QueueHandles)> =
            self.queues.iter().map(|(&id, &(u, h))| (id, u, h)).collect();
        let active: Vec<GpuLease> = self.leases.values().cloned().collect();
        let mut updated = 0u32;

        if active.is_empty() {
            if self.lease_held {
                let _ = self.backend.release_resp_lease();
                self.lease_held = false;
            }
            for (_, _, h) in entries {
                if h.is_compositor {
                    if self.apply_handle_policy(&h, GPU_PRIO_CRITICAL, GPU_WEIGHT_COMPOSITOR) {
                        updated += 1;
                    }
                } else if self.apply_handle_policy(&h, GPU_PRIO_NORMAL, GPU_WEIGHT_U1) {
                    updated += 1;
                }
            }
            return updated;
        }

        for (_, uid, h) in entries {
            if h.is_compositor {
                if self.apply_handle_policy(&h, GPU_PRIO_CRITICAL, GPU_WEIGHT_COMPOSITOR) {
                    updated += 1;
                }
                continue;
            }
            let is_u0 = active
                .iter()
                .any(|l| l.u0_uid == uid || l.worker_uids.contains(&uid));
            let is_u1 = !is_u0 && active.iter().any(|l| l.u1_uids.contains(&uid));
            let (prio, weight) = if is_u0 {
                (GPU_PRIO_HIGH, GPU_WEIGHT_U0)
            } else if is_u1 {
                (GPU_PRIO_NORMAL, GPU_WEIGHT_U1)
            } else {
                (GPU_PRIO_LOW, GPU_WEIGHT_U2)
            };
            if self.apply_handle_policy(&h, prio, weight) {
                updated += 1;
            }
        }
        updated
    }

    pub fn set_priority_lease(
        &mut self,
        conn_id: u64,
        lease_id: u64,
        u0_uid: u32,
        u1_uids: Vec<u32>,
        worker_uids: Vec<u32>,
        ttl_ms: u64,
        now: Instant,
    ) -> FrescodReply {
        if lease_id == 0 {
            return FrescodReply::Denied {
                reason: "lease_id must be non-zero".into(),
            };
        }
        if u0_uid == 0 {
            return FrescodReply::Denied {
                reason: "u0_uid must be non-zero".into(),
            };
        }
        if u1_uids.len() > MAX_UIDS_PER_TIER || worker_uids.len() > MAX_UIDS_PER_TIER {
            return FrescodReply::Denied {
                reason: "too many uids in gpu priority lease".into(),
            };
        }
        if !self.leases.contains_key(&(conn_id, lease_id)) && self.leases.len() >= MAX_LEASES {
            return FrescodReply::Denied {
                reason: "too many gpu priority leases".into(),
            };
        }
        let eff_ms = if ttl_ms == 0 {
            DEFAULT_TTL_MS
        } else {
            ttl_ms.clamp(MIN_TTL_MS, MAX_TTL_MS)
        };
        if let Err(e) = self.backend.acquire_resp_lease(eff_ms as u32) {
            if e.kind() != ErrorKind::NotFound {
                return FrescodReply::Denied {
                    reason: format!("gpu resp lease failed: {e}"),
                };
            }
        } else {
            self.lease_held = true;
        }
        self.leases.insert(
            (conn_id, lease_id),
            GpuLease {
                u0_uid,
                u1_uids,
                worker_uids,
                expires_at: now + Duration::from_millis(eff_ms),
            },
        );
        let updated_queues = self.reconcile_priorities(now);
        FrescodReply::GpuPriorityOk {
            lease_id,
            expires_in_ms: eff_ms,
            updated_queues,
        }
    }

    pub fn clear_priority_lease(&mut self, conn_id: u64, lease_id: u64, now: Instant) -> FrescodReply {
        self.leases.remove(&(conn_id, lease_id));
        self.reconcile_priorities(now);
        FrescodReply::Released { lease_id }
    }

    pub fn on_disconnect(&mut self, conn_id: u64, now: Instant) -> usize {
        let before = self.leases.len();
        self.leases.retain(|&(cid, _), _| cid != conn_id);
        let dropped = before.saturating_sub(self.leases.len());
        if dropped > 0 {
            self.reconcile_priorities(now);
        }
        dropped
    }

    pub fn prune_expired(&mut self, now: Instant) -> usize {
        let before = self.leases.len();
        self.leases.retain(|_, l| l.expires_at > now);
        let dropped = before.saturating_sub(self.leases.len());
        if dropped > 0 {
            self.reconcile_priorities(now);
        }
        dropped
    }

    pub fn has_live_lease_for(&self, conn_id: u64, now: Instant) -> bool {
        self.leases
            .iter()
            .any(|(&(cid, _), l)| cid == conn_id && l.expires_at > now)
    }

    /// Proactive VRAM eviction strictly capped to occluded background (`LOW` only, never `NORMAL`/`HIGH`/`CRITICAL`).
    pub fn evict_background_vram(&mut self, max_priority: u32, target_bytes: u64) -> FrescodReply {
        if max_priority > GPU_PRIO_LOW {
            return FrescodReply::Denied {
                reason: "evict_background_vram only targets LOW background queues".into(),
            };
        }
        match self.backend.evict_vram(max_priority, target_bytes) {
            Ok((freed_bytes, evicted_bos, suspended_queues)) => FrescodReply::VramEvicted {
                freed_bytes,
                evicted_bos,
                suspended_queues,
            },
            Err(e) => FrescodReply::Denied {
                reason: format!("vram evict failed: {e}"),
            },
        }
    }
}

/// Geometry and VRR state of one display output head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadGeometry {
    pub output_id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub vrr_enabled: bool,
    pub present: bool,
    pub mirrored: bool,
}

/// Candidate fullscreen client surface for single-output primary-plane direct scanout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullscreenOutputSurface {
    pub surface_id: u32,
    pub uid: u32,
    pub output_id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub opaque: bool,
    pub scanout_compatible_format: bool,
    pub has_covering_overlay: bool,
    pub active_viewer: bool,
    pub mirrored: bool,
}

/// Per-output primary-plane scanout decision (`docs/spec/game-mode.md` §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanoutPathDecision {
    DirectPrimaryPlane {
        output_id: u32,
        surface_id: u32,
        uid: u32,
        preserve_vrr: bool,
        issue_modeset: bool,
    },
    CompositedFallback {
        reason: &'static str,
        preserve_vrr: bool,
        issue_modeset: bool,
    },
}

/// Covering compositor overlay kind for per-output direct-scanout eligibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputOverlayKind {
    WmHudPill,
    WmNotification,
    WmDialog,
    WmChrome,
}

/// Active overlay metadata reported to direct-scanout evaluation on an output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputOverlay {
    pub surface_id: u32,
    pub output_id: u32,
    pub kind: OutputOverlayKind,
    pub visible: bool,
}

/// True when any visible covering overlay targets `output_id`.
pub fn output_has_covering_overlay(output_id: u32, overlays: &[OutputOverlay]) -> bool {
    overlays
        .iter()
        .any(|o| o.visible && o.output_id == output_id)
}

/// Evaluate whether `head` can scan out `candidate` directly on its primary plane
/// without issuing a `MODESET` (preserving VRR across Game Mode transitions).
pub fn decide_per_output_direct_scanout(
    head: &HeadGeometry,
    candidate: Option<&FullscreenOutputSurface>,
) -> ScanoutPathDecision {
    let fallback = |reason: &'static str| ScanoutPathDecision::CompositedFallback {
        reason,
        preserve_vrr: head.vrr_enabled,
        issue_modeset: false,
    };
    if !head.present {
        return fallback("output not present");
    }
    if head.mirrored {
        return fallback("output is mirrored");
    }
    let Some(c) = candidate else {
        return fallback("no fullscreen surface on output");
    };
    if c.output_id != head.output_id {
        return fallback("surface on another output");
    }
    if c.active_viewer {
        return fallback("remote viewer active");
    }
    if c.mirrored || !c.opaque {
        return fallback("non-opaque surface");
    }
    if !c.scanout_compatible_format {
        return fallback("incompatible pixel format");
    }
    if c.has_covering_overlay {
        return fallback("composited overlay above surface");
    }
    if (c.x, c.y, c.width, c.height) != (head.x, head.y, head.width, head.height) {
        return fallback("geometry does not cover output");
    }
    ScanoutPathDecision::DirectPrimaryPlane {
        output_id: head.output_id,
        surface_id: c.surface_id,
        uid: c.uid,
        preserve_vrr: head.vrr_enabled,
        issue_modeset: false,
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

/// RAII guard holding one slot in `ACTIVE_CONNS` (or a test counter) until the
/// connection handler returns, fails to spawn, or unwinds.
struct ActiveConnGuard<'a> {
    counter: &'a AtomicUsize,
}

impl Drop for ActiveConnGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Release);
    }
}

fn try_acquire_conn_slot(counter: &AtomicUsize) -> Option<ActiveConnGuard<'_>> {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            (cur < MAX_CONNECTIONS).then_some(cur + 1)
        })
        .ok()
        .map(|_| ActiveConnGuard { counter })
}

fn notify_wake() {
    if let Some(cb) = WAKE_CB.get() {
        cb();
    }
}

fn gpu_state() -> &'static Mutex<GpuPriorityState> {
    static GPU: OnceLock<Mutex<GpuPriorityState>> = OnceLock::new();
    GPU.get_or_init(|| {
        Mutex::new(GpuPriorityState::new(Box::new(DevGpuSched::new(
            DEFAULT_GPU_SCHED_DEV,
        ))))
    })
}

/// Register a non-compositor F6/scene GPU context (`uid -> QueueHandles`).
pub fn register_gpu_context(uid: u32, vm_fd: i32, queue_fd: Option<i32>, engine: u32) -> u64 {
    gpu_state().lock().unwrap().register_app_context(
        uid,
        QueueHandles {
            vm_fd,
            queue_fd,
            engine,
            is_compositor: false,
        },
    )
}

/// Register `frescod`'s own composite queue (Gap 7: `GPU_PRIO_CRITICAL` exclusive).
pub fn register_compositor_queue(vm_fd: i32, queue_fd: Option<i32>) -> u64 {
    gpu_state().lock().unwrap().register_compositor_queue(QueueHandles {
        vm_fd,
        queue_fd,
        engine: 0,
        is_compositor: true,
    })
}

/// Unregister a previously registered GPU context/queue.
pub fn unregister_gpu_context(ctx_id: u64) {
    gpu_state().lock().unwrap().unregister_context(ctx_id);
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

pub fn resume_generation() -> u64 {
    keep_screen_state().lock().unwrap().resume_generation()
}

pub fn next_wake() -> Option<Duration> {
    keep_screen_state().lock().unwrap().next_wake(Instant::now())
}

fn handle_request(
    conn_id: u64,
    req: FrescodRequest,
    keep: &Mutex<KeepScreenOnState>,
    activity: &Mutex<RenderActivityTracker>,
    gpu: Option<&Mutex<GpuPriorityState>>,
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
        FrescodRequest::SetGpuPriority {
            lease_id,
            u0_uid,
            u1_uids,
            worker_uids,
            ttl_ms,
        } => {
            let reply = match gpu {
                Some(g) => g.lock().unwrap().set_priority_lease(
                    conn_id,
                    lease_id,
                    u0_uid,
                    u1_uids,
                    worker_uids,
                    ttl_ms,
                    now,
                ),
                None => FrescodReply::Denied {
                    reason: "gpu priority state unavailable".into(),
                },
            };
            (reply, false)
        }
        FrescodRequest::ClearGpuPriority { lease_id } => {
            let reply = match gpu {
                Some(g) => g.lock().unwrap().clear_priority_lease(conn_id, lease_id, now),
                None => FrescodReply::Released { lease_id },
            };
            (reply, false)
        }
        FrescodRequest::EvictBackgroundVram {
            max_priority,
            target_bytes,
        } => {
            let reply = match gpu {
                Some(g) => g.lock().unwrap().evict_background_vram(max_priority, target_bytes),
                None => FrescodReply::Denied {
                    reason: "gpu priority state unavailable".into(),
                },
            };
            (reply, false)
        }
        FrescodRequest::SetDisplayBlank { blank } => {
            keep.lock().unwrap().set_forced_blank(blank, now);
            (FrescodReply::DisplayBlankOk { blank }, true)
        }
        FrescodRequest::QueryIdleMs => {
            let g = keep.lock().unwrap();
            (
                FrescodReply::IdleMs {
                    idle_ms: g.idle_ms(now),
                    blanked: g.blanked,
                },
                false,
            )
        }
    }
}

fn serve_client(
    stream: UnixStream,
    conn_id: u64,
    keep: Arc<Mutex<KeepScreenOnState>>,
    activity: Arc<Mutex<RenderActivityTracker>>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    serve_client_inner(
        stream,
        conn_id,
        &keep,
        &activity,
        None,
        wake.as_deref().map(|f| f as &dyn Fn()),
    );
}

fn serve_client_inner(
    mut stream: UnixStream,
    conn_id: u64,
    keep: &Mutex<KeepScreenOnState>,
    activity: &Mutex<RenderActivityTracker>,
    gpu: Option<&Mutex<GpuPriorityState>>,
    wake: Option<&dyn Fn()>,
) {
    // Poll at <= 250 ms so SIGSTOP'd clients' TTL-scoped GPU and blanking
    // leases expire promptly (`<= ttl_ms + 250 ms <= 10.25 s`) even without EOF.
    const POLL_TIMEOUT: Duration = Duration::from_millis(250);
    const IDLE_CLOSE: Duration = Duration::from_secs(12);
    let _ = stream.set_read_timeout(Some(POLL_TIMEOUT));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut idle_since: Option<Instant> = None;
    loop {
        match read_frame_bytes(&mut stream, MAX_FRAME_BYTES) {
            Ok(None) => break,
            Ok(Some(bytes)) => {
                idle_since = None;
                let now = Instant::now();
                let (reply, changed) = match FrescodRequest::from_json_bytes(&bytes) {
                    Ok(req) => handle_request(conn_id, req, keep, activity, gpu, now),
                    Err(reason) => (FrescodReply::Denied { reason: reason.into() }, false),
                };
                if write_frame_bytes(&mut stream, &reply.to_json_bytes()).is_err() {
                    break;
                }
                if changed {
                    if let Some(w) = wake {
                        w();
                    }
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                let now = Instant::now();
                let (keep_pruned, keep_live) = {
                    let mut k = keep.lock().unwrap();
                    let pruned = k.prune_expired(now);
                    let live = k.has_live_lease_for(conn_id, now);
                    (pruned, live)
                };
                if keep_pruned > 0 {
                    if let Some(w) = wake {
                        w();
                    }
                }
                let gpu_live = gpu.map_or(false, |gm| {
                    let mut g = gm.lock().unwrap();
                    g.prune_expired(now);
                    g.has_live_lease_for(conn_id, now)
                });
                if keep_live || gpu_live {
                    idle_since = None;
                } else {
                    let since = *idle_since.get_or_insert(now);
                    if now.saturating_duration_since(since) >= IDLE_CLOSE {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    let now = Instant::now();
    if let Some(gm) = gpu {
        gm.lock().unwrap().on_disconnect(conn_id, now);
    }
    if keep.lock().unwrap().on_disconnect(conn_id) > 0 {
        if let Some(w) = wake {
            w();
        }
    }
}

const MAX_INHERITED_LISTEN_FDS: usize = 12;

static TAKEN_LISTEN_FDS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// How a Game Mode socket listener was acquired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Adopted from supervisor pre-bind (`ATRIUM_LISTEN_FDS` / `ATRIUM_LISTEN_PATHS`).
    Inherited,
    /// Freshly bound directly by `frescod` (fallback outside supervisor pre-bind).
    Bound,
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
mod listen_ffi {
    // Verified identical across FreeBSD 16 (`sys/socket.h`, `sys/fcntl.h`) and macOS SDK.
    pub(super) const SOL_SOCKET: i32 = 0xffff;
    pub(super) const SO_ACCEPTCONN: i32 = 0x0002;
    pub(super) const SO_TYPE: i32 = 0x1008;
    pub(super) const SOCK_STREAM: i32 = 1;
    pub(super) const AF_UNIX: u8 = 1;
    pub(super) const F_GETFD: i32 = 1;
    pub(super) const F_SETFD: i32 = 2;
    pub(super) const FD_CLOEXEC: i32 = 1;

    #[repr(C)]
    pub(super) struct SockAddrBuf {
        pub(super) sa_len: u8,
        pub(super) sa_family: u8,
        pub(super) sa_data: [u8; 254],
    }

    extern "C" {
        pub(super) fn getsockopt(
            socket: i32,
            level: i32,
            option_name: i32,
            option_value: *mut core::ffi::c_void,
            option_len: *mut u32,
        ) -> i32;
        pub(super) fn getsockname(
            socket: i32,
            address: *mut SockAddrBuf,
            address_len: *mut u32,
        ) -> i32;
        #[cfg(target_os = "macos")]
        pub(super) fn getpeername(
            socket: i32,
            address: *mut SockAddrBuf,
            address_len: *mut u32,
        ) -> i32;
        pub(super) fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
fn is_inherited_unix_stream_listener(fd: i32) -> bool {
    if fd < 0 {
        return false;
    }
    let mut socktype: i32 = 0;
    let mut type_len: u32 = std::mem::size_of::<i32>() as u32;
    let mut addr = listen_ffi::SockAddrBuf {
        sa_len: 0,
        sa_family: 0,
        sa_data: [0; 254],
    };
    let mut addr_len: u32 = std::mem::size_of::<listen_ffi::SockAddrBuf>() as u32;
    // SAFETY: `getsockopt`, `getsockname`, and `getpeername` only write into stack
    // locals whose capacities are passed via the corresponding `*_len` out-parameters.
    unsafe {
        if listen_ffi::getsockopt(
            fd,
            listen_ffi::SOL_SOCKET,
            listen_ffi::SO_TYPE,
            (&mut socktype as *mut i32).cast(),
            &mut type_len,
        ) != 0
            || type_len < std::mem::size_of::<i32>() as u32
            || socktype != listen_ffi::SOCK_STREAM
        {
            return false;
        }
        if listen_ffi::getsockname(fd, &mut addr, &mut addr_len) != 0
            || addr_len < 2
            || addr.sa_family != listen_ffi::AF_UNIX
        {
            return false;
        }

        let mut acceptconn: i32 = 0;
        let mut accept_len: u32 = std::mem::size_of::<i32>() as u32;
        let rc = listen_ffi::getsockopt(
            fd,
            listen_ffi::SOL_SOCKET,
            listen_ffi::SO_ACCEPTCONN,
            (&mut acceptconn as *mut i32).cast(),
            &mut accept_len,
        );
        #[cfg(target_os = "freebsd")]
        {
            if rc != 0 || accept_len < std::mem::size_of::<i32>() as u32 || acceptconn == 0 {
                return false;
            }
        }
        #[cfg(target_os = "macos")]
        {
            // macOS XNU returns ENOPROTOOPT on SO_ACCEPTCONN for AF_UNIX sockets;
            // if supported, honor it, otherwise verify bound path + unconnected state.
            if rc == 0 {
                if accept_len < std::mem::size_of::<i32>() as u32 || acceptconn == 0 {
                    return false;
                }
            } else if addr_len <= 2 {
                return false;
            } else {
                let mut peer = listen_ffi::SockAddrBuf {
                    sa_len: 0,
                    sa_family: 0,
                    sa_data: [0; 254],
                };
                let mut peer_len: u32 = std::mem::size_of::<listen_ffi::SockAddrBuf>() as u32;
                if listen_ffi::getpeername(fd, &mut peer, &mut peer_len) == 0 {
                    return false;
                }
            }
        }
    }
    true
}

#[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
fn is_inherited_unix_stream_listener(_fd: i32) -> bool {
    false
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
fn set_cloexec(fd: i32) -> bool {
    // SAFETY: `fcntl` operates on a validated open file descriptor held by
    // this process, passing the C-variadic `i32` flag mask on `F_SETFD`.
    unsafe {
        let flags = listen_ffi::fcntl(fd, listen_ffi::F_GETFD);
        if flags < 0 {
            return false;
        }
        if (flags & listen_ffi::FD_CLOEXEC) != 0 {
            return true;
        }
        listen_ffi::fcntl(fd, listen_ffi::F_SETFD, flags | listen_ffi::FD_CLOEXEC) == 0
    }
}

#[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
fn set_cloexec(_fd: i32) -> bool {
    false
}

fn adopt_inherited_listener_from(
    first: i32,
    path: &Path,
    fds: Option<&str>,
    paths: Option<&str>,
) -> Option<UnixListener> {
    use std::os::fd::{FromRawFd, OwnedFd};
    if first < 0 || path.as_os_str().is_empty() {
        return None;
    }
    let n: usize = fds?.trim().parse().ok()?;
    if n == 0 || n > MAX_INHERITED_LISTEN_FDS {
        return None;
    }
    let idx = paths?
        .split(':')
        .take(n)
        .position(|p| !p.is_empty() && Path::new(p) == path)?;
    let fd = first.checked_add(i32::try_from(idx).ok()?)?;

    let mut taken = TAKEN_LISTEN_FDS.lock().unwrap_or_else(|e| e.into_inner());
    if taken.contains(&fd) || !is_inherited_unix_stream_listener(fd) || !set_cloexec(fd) {
        return None;
    }
    taken.push(fd);
    // SAFETY: `jaild` (or unit-test `dup2`) placed a verified listening `AF_UNIX`
    // `SOCK_STREAM` socket at `fd`, `FD_CLOEXEC` is set, and `TAKEN_LISTEN_FDS`
    // guarantees at most one `OwnedFd` / `UnixListener` owner is created for `fd`.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    Some(UnixListener::from(owned))
}

fn adopt_or_bind_listener_from(
    first: i32,
    path: &Path,
    fds: Option<&str>,
    paths: Option<&str>,
) -> io::Result<(UnixListener, Origin)> {
    if let Some(listener) = adopt_inherited_listener_from(first, path, fds, paths) {
        return Ok((listener, Origin::Inherited));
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
    Ok((listener, Origin::Bound))
}

/// Adopt a supervisor-inherited listener for `path` if handed via `ATRIUM_LISTEN_FDS`
/// / `ATRIUM_LISTEN_PATHS`, or fall back to binding `path` directly with mode `0666`.
pub fn adopt_or_bind_listener(path: &Path) -> io::Result<(UnixListener, Origin)> {
    let fds = std::env::var("ATRIUM_LISTEN_FDS").ok();
    let paths = std::env::var("ATRIUM_LISTEN_PATHS").ok();
    adopt_or_bind_listener_from(3, path, fds.as_deref(), paths.as_deref())
}

fn spawn_authenticated_server<F>(path: &Path, handler: F) -> io::Result<()>
where
    F: Fn(UnixStream, u64) + Send + Sync + 'static,
{
    let (listener, origin) = adopt_or_bind_listener(path)?;
    eprintln!(
        "frescod: game-mode socket on {} ({})",
        path.display(),
        match origin {
            Origin::Inherited => "inherited",
            Origin::Bound => "bound",
        }
    );
    let handler = Arc::new(handler);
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
                let Some(conn_guard) = try_acquire_conn_slot(&ACTIVE_CONNS) else {
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                    let _ = write_frame_bytes(
                        &mut stream,
                        &FrescodReply::Denied {
                            reason: "too many gamemode connections".into(),
                        }
                        .to_json_bytes(),
                    );
                    drop(stream);
                    continue;
                };
                let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
                let h = Arc::clone(&handler);
                if let Err(err) = std::thread::Builder::new()
                    .name(format!("frescod-gm-{conn_id}"))
                    .spawn(move || {
                        let _conn_guard = conn_guard;
                        h(stream, conn_id);
                    })
                {
                    eprintln!("frescod: failed to spawn gamemode client thread {conn_id}: {err}");
                }
            }
        })?;
    Ok(())
}

/// Bind and serve `/var/run/atrium/fresco-gamemode/fresco-gamemode.sock` (or `$FRESCOD_GAMEMODE_SOCK`).
pub fn serve(path: &Path, wake: Option<Box<dyn Fn() + Send + Sync>>) -> io::Result<()> {
    if let Some(cb) = wake {
        let _ = WAKE_CB.set(cb);
    }
    spawn_authenticated_server(path, serve_connection_global)
}

/// Serve peer-authenticated `fresco-gamemode.sock` over caller-owned state (shared
/// with `serve` so integration probes test the identical auth & 250 ms TTL loop).
pub fn serve_with_state(
    path: &Path,
    keep: Arc<Mutex<KeepScreenOnState>>,
    activity: Arc<Mutex<RenderActivityTracker>>,
    gpu: Arc<Mutex<GpuPriorityState>>,
) -> io::Result<()> {
    spawn_authenticated_server(path, move |stream, conn_id| {
        serve_client_inner(stream, conn_id, &keep, &activity, Some(&gpu), None);
    })
}

fn serve_connection_global(stream: UnixStream, conn_id: u64) {
    serve_client_inner(
        stream,
        conn_id,
        keep_screen_state(),
        activity_state(),
        Some(gpu_state()),
        Some(&notify_wake),
    );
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

    #[derive(Default)]
    struct MockSched {
        prios: HashMap<i32, u32>,
        weights: HashMap<i32, u64>,
        lease_active: bool,
        lease_ttls: Vec<u32>,
        evictions: Vec<(u32, u64)>,
    }

    struct SharedMock(Arc<Mutex<MockSched>>);

    impl GpuSchedBackend for SharedMock {
        fn set_priority(&mut self, queue_fd: i32, prio: u32) -> io::Result<()> {
            self.0.lock().unwrap().prios.insert(queue_fd, prio);
            Ok(())
        }
        fn set_weight(&mut self, target_fd: i32, weight: u64) -> io::Result<()> {
            self.0.lock().unwrap().weights.insert(target_fd, weight);
            Ok(())
        }
        fn acquire_resp_lease(&mut self, ttl_ms: u32) -> io::Result<()> {
            let mut g = self.0.lock().unwrap();
            g.lease_active = true;
            g.lease_ttls.push(ttl_ms);
            Ok(())
        }
        fn release_resp_lease(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().lease_active = false;
            Ok(())
        }
        fn evict_vram(&mut self, max_priority: u32, target_bytes: u64) -> io::Result<(u64, u32, u32)> {
            self.0.lock().unwrap().evictions.push((max_priority, target_bytes));
            Ok((target_bytes, 4, 2))
        }
    }

    #[test]
    fn gpu_priority_registry_enforces_gap7_tiers_and_reverts_on_eof_or_ttl() {
        let mock = Arc::new(Mutex::new(MockSched::default()));
        let mut st = GpuPriorityState::new(Box::new(SharedMock(Arc::clone(&mock))));
        // Compositor queue starts CRITICAL (3).
        let _comp_id = st.register_compositor_queue(QueueHandles {
            vm_fd: 10,
            queue_fd: Some(100),
            engine: 0,
            is_compositor: true,
        });
        // Even if an app tries to pass is_compositor=true, Gap 7 strips it to false.
        let _u0 = st.register_app_context(
            50001,
            QueueHandles {
                vm_fd: 20,
                queue_fd: Some(200),
                engine: 0,
                is_compositor: true,
            },
        );
        let _worker = st.register_app_context(
            50004,
            QueueHandles {
                vm_fd: 21,
                queue_fd: Some(201),
                engine: 0,
                is_compositor: false,
            },
        );
        let _u1 = st.register_app_context(
            50002,
            QueueHandles {
                vm_fd: 22,
                queue_fd: Some(202),
                engine: 0,
                is_compositor: false,
            },
        );
        let _u2 = st.register_app_context(
            50003,
            QueueHandles {
                vm_fd: 23,
                queue_fd: Some(203),
                engine: 0,
                is_compositor: false,
            },
        );

        let t0 = Instant::now();
        let rep = st.set_priority_lease(1, 42, 50001, vec![50002], vec![50004], 7_500, t0);
        assert_eq!(
            rep,
            FrescodReply::GpuPriorityOk {
                lease_id: 42,
                expires_in_ms: 7_500,
                updated_queues: 5,
            }
        );
        {
            let m = mock.lock().unwrap();
            assert!(m.lease_active);
            assert_eq!(m.prios.get(&100), Some(&GPU_PRIO_CRITICAL));
            assert_eq!(m.prios.get(&200), Some(&GPU_PRIO_HIGH));
            assert_eq!(m.prios.get(&201), Some(&GPU_PRIO_HIGH));
            assert_eq!(m.prios.get(&202), Some(&GPU_PRIO_NORMAL));
            assert_eq!(m.prios.get(&203), Some(&GPU_PRIO_LOW));
            assert_eq!(m.weights.get(&200), Some(&GPU_WEIGHT_U0));
            assert_eq!(m.weights.get(&203), Some(&GPU_WEIGHT_U2));
        }

        // VRAM eviction refuses NORMAL/HIGH/CRITICAL and evicts LOW only.
        assert!(matches!(
            st.evict_background_vram(GPU_PRIO_NORMAL, 64 << 20),
            FrescodReply::Denied { .. }
        ));
        assert!(matches!(
            st.evict_background_vram(GPU_PRIO_HIGH, 64 << 20),
            FrescodReply::Denied { .. }
        ));
        assert_eq!(
            st.evict_background_vram(GPU_PRIO_LOW, 64 << 20),
            FrescodReply::VramEvicted {
                freed_bytes: 64 << 20,
                evicted_bos: 4,
                suspended_queues: 2,
            }
        );

        // TTL expiry reverts all non-compositor queues to NORMAL and releases RESP_LEASE.
        assert_eq!(st.prune_expired(t0 + Duration::from_secs(8)), 1);
        {
            let m = mock.lock().unwrap();
            assert!(!m.lease_active);
            assert_eq!(m.prios.get(&100), Some(&GPU_PRIO_CRITICAL));
            assert_eq!(m.prios.get(&200), Some(&GPU_PRIO_NORMAL));
            assert_eq!(m.prios.get(&203), Some(&GPU_PRIO_NORMAL));
        }

        // Re-acquire and drop via socket EOF (`on_disconnect`) -> immediate revert.
        assert!(matches!(
            st.set_priority_lease(9, 43, 50001, vec![], vec![], 0, t0 + Duration::from_secs(9)),
            FrescodReply::GpuPriorityOk { expires_in_ms: DEFAULT_TTL_MS, .. }
        ));
        assert!(mock.lock().unwrap().lease_active);
        assert_eq!(st.on_disconnect(9, t0 + Duration::from_secs(10)), 1);
        assert!(!mock.lock().unwrap().lease_active);

        // Wire round-trip and oversized array rejection.
        let req = FrescodRequest::SetGpuPriority {
            lease_id: 7,
            u0_uid: 50001,
            u1_uids: vec![50002],
            worker_uids: vec![50004],
            ttl_ms: 8000,
        };
        assert_eq!(FrescodRequest::from_json_bytes(&req.to_json_bytes()).unwrap(), req);
        let too_many = vec![1u32; MAX_UID_LIST + 1];
        let bad = format!(r#"{{"op":"set_gpu_priority","lease_id":1,"u0_uid":1,"u1_uids":{}}}"#, format_u32_array(&too_many));
        assert!(FrescodRequest::from_json_bytes(bad.as_bytes()).is_err());
    }

    #[test]
    fn direct_scanout_fast_path_preserves_vrr_without_modeset() {
        let h0 = HeadGeometry {
            output_id: 0,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            refresh_mhz: 120_000,
            vrr_enabled: true,
            present: true,
            mirrored: false,
        };
        let surf = FullscreenOutputSurface {
            surface_id: 5,
            uid: 50001,
            output_id: 0,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            opaque: true,
            scanout_compatible_format: true,
            has_covering_overlay: false,
            active_viewer: false,
            mirrored: false,
        };
        assert_eq!(
            decide_per_output_direct_scanout(&h0, Some(&surf)),
            ScanoutPathDecision::DirectPrimaryPlane {
                output_id: 0,
                surface_id: 5,
                uid: 50001,
                preserve_vrr: true,
                issue_modeset: false,
            }
        );
        // Allowed overlay above game falls back to composited without MODESET and keeps VRR.
        let overlaid = FullscreenOutputSurface {
            has_covering_overlay: true,
            ..surf
        };
        assert_eq!(
            decide_per_output_direct_scanout(&h0, Some(&overlaid)),
            ScanoutPathDecision::CompositedFallback {
                reason: "composited overlay above surface",
                preserve_vrr: true,
                issue_modeset: false,
            }
        );
    }

    #[test]
    fn sigstop_silent_gpu_lease_reverts_promptly_within_ttl() {
        let mock = Arc::new(Mutex::new(MockSched::default()));
        let mut st = GpuPriorityState::new(Box::new(SharedMock(Arc::clone(&mock))));
        st.register_compositor_queue(QueueHandles {
            vm_fd: 10,
            queue_fd: Some(100),
            engine: 0,
            is_compositor: true,
        });
        st.register_app_context(
            50001,
            QueueHandles {
                vm_fd: 20,
                queue_fd: Some(200),
                engine: 0,
                is_compositor: false,
            },
        );
        let gpu = Arc::new(Mutex::new(st));
        let keep = Arc::new(Mutex::new(KeepScreenOnState::new(None, Instant::now())));
        let act = Arc::new(Mutex::new(RenderActivityTracker::new()));

        let (server, mut client) = UnixStream::pair().expect("socketpair");
        let gpu_srv = Arc::clone(&gpu);
        let h = std::thread::spawn(move || {
            serve_client_inner(server, 1, &keep, &act, Some(&gpu_srv), None);
        });

        let req = FrescodRequest::SetGpuPriority {
            lease_id: 55,
            u0_uid: 50001,
            u1_uids: vec![],
            worker_uids: vec![],
            ttl_ms: 1000,
        };
        write_frame_bytes(&mut client, &req.to_json_bytes()).unwrap();
        let reply_bytes = read_frame_bytes(&mut client, MAX_FRAME_BYTES).unwrap().unwrap();
        assert!(matches!(
            FrescodReply::from_json_bytes(&reply_bytes),
            Ok(FrescodReply::GpuPriorityOk {
                lease_id: 55,
                expires_in_ms: 1000,
                ..
            })
        ));
        assert!(mock.lock().unwrap().lease_active);
        assert_eq!(mock.lock().unwrap().prios.get(&200), Some(&GPU_PRIO_HIGH));

        // Keep `client` open without sending heartbeats or EOF (simulating SIGSTOP).
        // The 250 ms poll loop must revert the GPU lease within ttl_ms + ~500 ms.
        let start = Instant::now();
        let mut reverted = false;
        while start.elapsed() < Duration::from_millis(2500) {
            let m = mock.lock().unwrap();
            if !m.lease_active && m.prios.get(&200) == Some(&GPU_PRIO_NORMAL) {
                reverted = true;
                break;
            }
            drop(m);
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(reverted, "SIGSTOP silent lease did not revert within 2.5 s");
        drop(client);
        h.join().unwrap();
    }

    #[test]
    fn moderamen_frescod_client_json_wire_parity() {
        // Exact serde JSON payloads emitted by `moderamen/src/downstream.rs::FrescodClient`.
        let set_json = br#"{"op":"set_gpu_priority","lease_id":99,"u0_uid":50001,"u1_uids":[50002,50003],"worker_uids":[50004],"ttl_ms":7500}"#;
        let parsed_set = FrescodRequest::from_json_bytes(set_json).unwrap();
        assert_eq!(
            parsed_set,
            FrescodRequest::SetGpuPriority {
                lease_id: 99,
                u0_uid: 50001,
                u1_uids: vec![50002, 50003],
                worker_uids: vec![50004],
                ttl_ms: 7500,
            }
        );
        assert_eq!(parsed_set.to_json_bytes(), set_json);

        // Reordered keys / whitespace must parse identically.
        let reordered = br#" { "ttl_ms": 7500, "u0_uid": 50001, "op": "set_gpu_priority", "lease_id": 99, "worker_uids": [50004], "u1_uids": [50002, 50003] } "#;
        assert_eq!(FrescodRequest::from_json_bytes(reordered).unwrap(), parsed_set);

        let clear_json = br#"{"op":"clear_gpu_priority","lease_id":99}"#;
        assert_eq!(
            FrescodRequest::from_json_bytes(clear_json).unwrap(),
            FrescodRequest::ClearGpuPriority { lease_id: 99 }
        );
        assert_eq!(
            FrescodRequest::ClearGpuPriority { lease_id: 99 }.to_json_bytes(),
            clear_json
        );

        let evict_json = br#"{"op":"evict_background_vram","max_priority":0,"target_bytes":67108864}"#;
        assert_eq!(
            FrescodRequest::from_json_bytes(evict_json).unwrap(),
            FrescodRequest::EvictBackgroundVram {
                max_priority: 0,
                target_bytes: 67_108_864,
            }
        );
        assert_eq!(
            FrescodRequest::EvictBackgroundVram {
                max_priority: 0,
                target_bytes: 67_108_864,
            }
            .to_json_bytes(),
            evict_json
        );

        // Drive real framed socket exchange with `serve_client_inner`.
        let mock = Arc::new(Mutex::new(MockSched::default()));
        let mut st = GpuPriorityState::new(Box::new(SharedMock(Arc::clone(&mock))));
        st.register_compositor_queue(QueueHandles {
            vm_fd: 10,
            queue_fd: Some(100),
            engine: 0,
            is_compositor: true,
        });
        st.register_app_context(
            50001,
            QueueHandles {
                vm_fd: 20,
                queue_fd: Some(200),
                engine: 0,
                is_compositor: false,
            },
        );
        let gpu = Arc::new(Mutex::new(st));
        let keep = Arc::new(Mutex::new(KeepScreenOnState::new(None, Instant::now())));
        let act = Arc::new(Mutex::new(RenderActivityTracker::new()));
        let (server, mut client) = UnixStream::pair().unwrap();
        let gpu_srv = Arc::clone(&gpu);
        let h = std::thread::spawn(move || {
            serve_client_inner(server, 7, &keep, &act, Some(&gpu_srv), None);
        });

        write_frame_bytes(&mut client, set_json).unwrap();
        let rep1 = read_frame_bytes(&mut client, MAX_FRAME_BYTES).unwrap().unwrap();
        assert_eq!(
            FrescodReply::from_json_bytes(&rep1).unwrap(),
            FrescodReply::GpuPriorityOk {
                lease_id: 99,
                expires_in_ms: 7500,
                updated_queues: 2,
            }
        );

        // NORMAL eviction denied; LOW eviction succeeds.
        let evict_normal = br#"{"op":"evict_background_vram","max_priority":1,"target_bytes":4096}"#;
        write_frame_bytes(&mut client, evict_normal).unwrap();
        let rep2 = read_frame_bytes(&mut client, MAX_FRAME_BYTES).unwrap().unwrap();
        assert!(matches!(
            FrescodReply::from_json_bytes(&rep2).unwrap(),
            FrescodReply::Denied { .. }
        ));

        write_frame_bytes(&mut client, evict_json).unwrap();
        let rep3 = read_frame_bytes(&mut client, MAX_FRAME_BYTES).unwrap().unwrap();
        assert_eq!(
            FrescodReply::from_json_bytes(&rep3).unwrap(),
            FrescodReply::VramEvicted {
                freed_bytes: 67_108_864,
                evicted_bos: 4,
                suspended_queues: 2,
            }
        );

        write_frame_bytes(&mut client, clear_json).unwrap();
        let rep4 = read_frame_bytes(&mut client, MAX_FRAME_BYTES).unwrap().unwrap();
        assert_eq!(
            FrescodReply::from_json_bytes(&rep4).unwrap(),
            FrescodReply::Released { lease_id: 99 }
        );

        drop(client);
        h.join().unwrap();
    }

    #[test]
    fn direct_scanout_recovers_immediately_when_wm_hud_pill_dismisses_on_output() {
        let h0 = HeadGeometry {
            output_id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            vrr_enabled: false,
            present: true,
            mirrored: false,
        };
        let h1 = HeadGeometry {
            output_id: 1,
            x: 1920,
            y: 0,
            width: 2560,
            height: 1440,
            refresh_mhz: 120_000,
            vrr_enabled: true,
            present: true,
            mirrored: false,
        };
        let s0 = FullscreenOutputSurface {
            surface_id: 2,
            uid: 50002,
            output_id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            opaque: true,
            scanout_compatible_format: true,
            has_covering_overlay: false,
            active_viewer: false,
            mirrored: false,
        };
        let mut s1 = FullscreenOutputSurface {
            surface_id: 7,
            uid: 50001,
            output_id: 1,
            x: 1920,
            y: 0,
            width: 2560,
            height: 1440,
            opaque: true,
            scanout_compatible_format: true,
            has_covering_overlay: false,
            active_viewer: false,
            mirrored: false,
        };

        // 1. Forum emits brief WmRole::Hud pill targeted to output_id = 1.
        let mut overlays = vec![OutputOverlay {
            surface_id: 8,
            output_id: 1,
            kind: OutputOverlayKind::WmHudPill,
            visible: true,
        }];
        s1.has_covering_overlay = output_has_covering_overlay(1, &overlays);
        assert!(s1.has_covering_overlay);
        assert_eq!(
            decide_per_output_direct_scanout(&h1, Some(&s1)),
            ScanoutPathDecision::CompositedFallback {
                reason: "composited overlay above surface",
                preserve_vrr: true,
                issue_modeset: false,
            }
        );
        // Output 0 has no covering overlay and stays unaffected.
        let s0_eval = FullscreenOutputSurface {
            has_covering_overlay: output_has_covering_overlay(0, &overlays),
            ..s0
        };
        assert_eq!(
            decide_per_output_direct_scanout(&h0, Some(&s0_eval)),
            ScanoutPathDecision::DirectPrimaryPlane {
                output_id: 0,
                surface_id: 2,
                uid: 50002,
                preserve_vrr: false,
                issue_modeset: false,
            }
        );

        // 2. Pill auto-dismisses after ~2 s -> direct scanout on output 1 recovers immediately without MODESET.
        overlays[0].visible = false;
        s1.has_covering_overlay = output_has_covering_overlay(1, &overlays);
        assert!(!s1.has_covering_overlay);
        assert_eq!(
            decide_per_output_direct_scanout(&h1, Some(&s1)),
            ScanoutPathDecision::DirectPrimaryPlane {
                output_id: 1,
                surface_id: 7,
                uid: 50001,
                preserve_vrr: true,
                issue_modeset: false,
            }
        );
    }

    #[test]
    fn op_slot_set_shm_frame_layout_matches_peregrinus_shm_slot_ring() {
        // Matches `fresco-protocol` `OP_SLOT_SET_SHM = 0x0023`, `EV_SLOT_RELEASED = 0x0029`,
        // `MAX_TEXTURE_BYTES = 96 MiB`, and `socket_server::handle_slot_set_shm` postcard framing.
        const OP_SLOT_SET_SHM: u16 = 0x0023;
        const EV_SLOT_RELEASED: u16 = 0x0029;
        const MAX_TEXTURE_BYTES: u64 = 96 * 1024 * 1024;
        assert_ne!(OP_SLOT_SET_SHM, EV_SLOT_RELEASED);

        fn push_varint_u64(out: &mut Vec<u8>, mut v: u64) {
            loop {
                let mut byte = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if v == 0 {
                    break;
                }
            }
        }
        fn take_varint_u64(inp: &[u8], off: &mut usize) -> Result<u64, &'static str> {
            let mut val = 0u64;
            let mut shift = 0u32;
            loop {
                let b = *inp.get(*off).ok_or("truncated varint")?;
                *off += 1;
                if shift >= 64 {
                    return Err("varint overflow");
                }
                val |= u64::from(b & 0x7f) << shift;
                if b & 0x80 == 0 {
                    return Ok(val);
                }
                shift += 7;
            }
        }

        #[derive(Debug, PartialEq, Eq)]
        struct WireShmPayload {
            slot_id: u32,
            buffer_index: u32,
            seq: u32,
            width: u32,
            height: u32,
            format: u32,
            byte_len: u64,
            damage: Option<[u32; 4]>,
        }

        fn encode_shm(p: &WireShmPayload) -> Vec<u8> {
            let mut v = Vec::new();
            push_varint_u64(&mut v, u64::from(p.slot_id));
            push_varint_u64(&mut v, u64::from(p.buffer_index));
            push_varint_u64(&mut v, u64::from(p.seq));
            push_varint_u64(&mut v, 0); // SlotKind::Texture
            push_varint_u64(&mut v, u64::from(p.width));
            push_varint_u64(&mut v, u64::from(p.height));
            push_varint_u64(&mut v, u64::from(p.format));
            push_varint_u64(&mut v, p.byte_len);
            match p.damage {
                None => v.push(0),
                Some([x, y, w, h]) => {
                    v.push(1);
                    for d in [x, y, w, h] {
                        push_varint_u64(&mut v, u64::from(d));
                    }
                }
            }
            v
        }

        fn decode_and_validate_shm(bytes: &[u8]) -> Result<WireShmPayload, &'static str> {
            let mut off = 0usize;
            let slot_id = u32::try_from(take_varint_u64(bytes, &mut off)?).map_err(|_| "slot_id")?;
            let buffer_index = u32::try_from(take_varint_u64(bytes, &mut off)?).map_err(|_| "buffer_index")?;
            let seq = u32::try_from(take_varint_u64(bytes, &mut off)?).map_err(|_| "seq")?;
            let kind = take_varint_u64(bytes, &mut off)?;
            if kind != 0 {
                return Err("bad SlotKind");
            }
            let width = u32::try_from(take_varint_u64(bytes, &mut off)?).map_err(|_| "width")?;
            let height = u32::try_from(take_varint_u64(bytes, &mut off)?).map_err(|_| "height")?;
            let format = u32::try_from(take_varint_u64(bytes, &mut off)?).map_err(|_| "format")?;
            let byte_len = take_varint_u64(bytes, &mut off)?;
            let has_dmg = *bytes.get(off).ok_or("missing damage tag")?;
            off += 1;
            let damage = match has_dmg {
                0 => None,
                1 => Some([
                    u32::try_from(take_varint_u64(bytes, &mut off)?).map_err(|_| "dx")?,
                    u32::try_from(take_varint_u64(bytes, &mut off)?).map_err(|_| "dy")?,
                    u32::try_from(take_varint_u64(bytes, &mut off)?).map_err(|_| "dw")?,
                    u32::try_from(take_varint_u64(bytes, &mut off)?).map_err(|_| "dh")?,
                ]),
                _ => return Err("bad damage option tag"),
            };
            if off != bytes.len() {
                return Err("trailing bytes");
            }
            if width == 0 || width > 8192 || height == 0 || height > 8192 {
                return Err("dimensions out of bounds");
            }
            let bpp = match format {
                0 => 4u64,
                1 => 1u64,
                _ => return Err("unsupported texture format"),
            };
            let expected = u64::from(width)
                .checked_mul(u64::from(height))
                .and_then(|px| px.checked_mul(bpp))
                .ok_or("overflow")?;
            if expected == 0 || expected != byte_len || expected > MAX_TEXTURE_BYTES {
                return Err("byte_len mismatch or > 96 MiB");
            }
            if let Some([dx, dy, dw, dh]) = damage {
                if dw == 0
                    || dh == 0
                    || dx.checked_add(dw).is_none_or(|r| r > width)
                    || dy.checked_add(dh).is_none_or(|b| b > height)
                {
                    return Err("damage out of bounds");
                }
            }
            Ok(WireShmPayload {
                slot_id,
                buffer_index,
                seq,
                width,
                height,
                format,
                byte_len,
                damage,
            })
        }

        // Triple-buffer sequence matching `ShmSlotRing` + `socket_server::handle_slot_set_shm` release event.
        for (buf_idx, seq) in [(0u32, 1u32), (1, 2), (2, 3), (0, 4)] {
            let pkt = WireShmPayload {
                slot_id: 9,
                buffer_index: buf_idx,
                seq,
                width: 1920,
                height: 1080,
                format: 0,
                byte_len: 1920 * 1080 * 4,
                damage: Some([100, 120, 320, 240]),
            };
            let wire = encode_shm(&pkt);
            let decoded = decode_and_validate_shm(&wire).unwrap();
            assert_eq!(decoded, pkt);

            // Server constructs EV_SLOT_RELEASED carrying window_id (= envelope flags), slot_id, buffer_index, seq.
            let mut rel_wire = Vec::new();
            for val in [5u32, decoded.slot_id, decoded.buffer_index, decoded.seq] {
                push_varint_u64(&mut rel_wire, u64::from(val));
            }
            let mut r_off = 0;
            assert_eq!(take_varint_u64(&rel_wire, &mut r_off).unwrap(), 5);
            assert_eq!(take_varint_u64(&rel_wire, &mut r_off).unwrap(), 9);
            assert_eq!(take_varint_u64(&rel_wire, &mut r_off).unwrap(), u64::from(buf_idx));
            assert_eq!(take_varint_u64(&rel_wire, &mut r_off).unwrap(), u64::from(seq));
            assert_eq!(r_off, rel_wire.len());
        }

        // Negative cases matching `socket_server::validate_shm_slot_payload`:
        let bad_len = encode_shm(&WireShmPayload {
            slot_id: 1,
            buffer_index: 0,
            seq: 1,
            width: 64,
            height: 64,
            format: 0,
            byte_len: 64 * 64 * 4 - 1,
            damage: None,
        });
        assert!(decode_and_validate_shm(&bad_len).is_err());

        let over_96mib = encode_shm(&WireShmPayload {
            slot_id: 1,
            buffer_index: 0,
            seq: 1,
            width: 8192,
            height: 4096,
            format: 0,
            byte_len: 8192 * 4096 * 4, // 128 MiB > 96 MiB
            damage: None,
        });
        assert!(decode_and_validate_shm(&over_96mib).is_err());

        let bad_damage = encode_shm(&WireShmPayload {
            slot_id: 1,
            buffer_index: 0,
            seq: 1,
            width: 100,
            height: 100,
            format: 0,
            byte_len: 100 * 100 * 4,
            damage: Some([90, 0, 20, 10]),
        });
        assert!(decode_and_validate_shm(&bad_damage).is_err());
    }

    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    #[test]
    fn inherited_listener_adopted_once_and_preserves_inode() {
        use std::os::fd::IntoRawFd;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        extern "C" {
            fn dup2(oldfd: i32, newfd: i32) -> i32;
            fn close(fd: i32) -> i32;
        }

        let dir = std::env::temp_dir().join(format!("frescod-gm-inherit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("fresco-gamemode.sock");

        // Supervisor pre-binds the socket with 0o660 and connects a client into the backlog.
        let sup_listener = UnixListener::bind(&sock_path).unwrap();
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o660)).unwrap();
        let before_ino = std::fs::metadata(&sock_path).unwrap().ino();
        let mut client = UnixStream::connect(&sock_path).unwrap();

        // Simulate jaild dup2 onto an isolated slot (310); dup2 clears FD_CLOEXEC.
        let raw = sup_listener.into_raw_fd();
        let test_fd = 310;
        // SAFETY: `raw` is a live listening socket owned by this test and `test_fd`
        // (310) is an isolated slot not used by any other test in this file.
        unsafe {
            assert_eq!(dup2(raw, test_fd), test_fd);
            close(raw);
            let pre_flags = listen_ffi::fcntl(test_fd, listen_ffi::F_GETFD);
            assert!(pre_flags >= 0);
            assert_eq!(pre_flags & listen_ffi::FD_CLOEXEC, 0);
        }

        let path_str = sock_path.to_str().unwrap();
        let (adopted, origin) =
            adopt_or_bind_listener_from(test_fd, &sock_path, Some("1"), Some(path_str)).unwrap();
        assert_eq!(origin, Origin::Inherited);
        assert_eq!(adopted.as_raw_fd(), test_fd);

        // SAFETY: `adopted` owns `test_fd` while live, so reading FD flags is valid.
        let post_flags = unsafe { listen_ffi::fcntl(adopted.as_raw_fd(), listen_ffi::F_GETFD) };
        assert!(post_flags >= 0);
        assert_eq!(post_flags & listen_ffi::FD_CLOEXEC, listen_ffi::FD_CLOEXEC);

        // Inode and supervisor permissions (0o660, not overwritten to 0o666) must remain intact.
        let md = std::fs::metadata(&sock_path).unwrap();
        assert_eq!(md.ino(), before_ino);
        assert_eq!(md.permissions().mode() & 0o777, 0o660);

        // Pre-connected backlog client is accepted immediately and passes data.
        let (mut accepted, _) = adopted.accept().unwrap();
        client.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        accepted.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");

        // Duplicate adoption of the same slot must be refused.
        assert!(adopt_inherited_listener_from(test_fd, &sock_path, Some("1"), Some(path_str)).is_none());

        drop(adopted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    #[test]
    fn inherited_listener_rejects_bad_fds_and_falls_back() {
        use std::os::fd::IntoRawFd;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixDatagram;

        extern "C" {
            fn dup2(oldfd: i32, newfd: i32) -> i32;
            fn close(fd: i32) -> i32;
        }

        let dir = std::env::temp_dir().join(format!("frescod-gm-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Non-socket regular file fd at slot 311 is rejected.
        let reg_path = dir.join("plain.txt");
        let reg_file = std::fs::File::create(&reg_path).unwrap();
        let reg_raw = reg_file.into_raw_fd();
        // SAFETY: `reg_raw` is an open regular file owned by this test; slot 311 is isolated.
        unsafe {
            assert_eq!(dup2(reg_raw, 311), 311);
            close(reg_raw);
        }
        let target_a = dir.join("a.sock");
        let target_a_str = target_a.to_str().unwrap();
        assert!(adopt_inherited_listener_from(311, &target_a, Some("1"), Some(target_a_str)).is_none());
        // SAFETY: closing isolated test slot 311 after rejection.
        unsafe { close(311); }

        // 2. Non-listening SOCK_DGRAM Unix socket at slot 312 is rejected.
        let dgram_path = dir.join("dgram.sock");
        let dgram = UnixDatagram::bind(&dgram_path).unwrap();
        let dgram_raw = dgram.into_raw_fd();
        // SAFETY: `dgram_raw` is a bound SOCK_DGRAM socket owned by this test; slot 312 is isolated.
        unsafe {
            assert_eq!(dup2(dgram_raw, 312), 312);
            close(dgram_raw);
        }
        assert!(adopt_inherited_listener_from(312, &target_a, Some("1"), Some(target_a_str)).is_none());
        // SAFETY: closing isolated test slot 312 after rejection.
        unsafe { close(312); }

        // 2b. Connected SOCK_STREAM Unix socket (not listening) is rejected.
        let (peer_a, _peer_b) = UnixStream::pair().unwrap();
        let peer_raw = peer_a.into_raw_fd();
        // SAFETY: `peer_raw` is a connected SOCK_STREAM owned by this test; slot 315 is isolated.
        unsafe {
            assert_eq!(dup2(peer_raw, 315), 315);
            close(peer_raw);
        }
        assert!(adopt_inherited_listener_from(315, &target_a, Some("1"), Some(target_a_str)).is_none());
        // SAFETY: closing isolated test slot 315 after rejection.
        unsafe { close(315); }

        // 3. Closed fd (slot 313), out-of-range index, over-cap count (>12), and missing env
        // all reject inheritance and fall back cleanly to Origin::Bound with mode 0o666.
        // SAFETY: closing isolated slot 313 guarantees EBADF.
        unsafe { close(313); }
        assert!(adopt_inherited_listener_from(313, &target_a, Some("1"), Some(target_a_str)).is_none());

        // Real listening socket at slot 314, but target path is at index 1 while ATRIUM_LISTEN_FDS=1.
        let real_path = dir.join("real.sock");
        let real_listener = UnixListener::bind(&real_path).unwrap();
        let real_raw = real_listener.into_raw_fd();
        // SAFETY: `real_raw` is a live listening socket owned by this test; slot 314 is isolated.
        unsafe {
            assert_eq!(dup2(real_raw, 314), 314);
            close(real_raw);
        }
        let paths_two = format!("/other.sock:{target_a_str}");
        assert!(adopt_inherited_listener_from(314, &target_a, Some("1"), Some(&paths_two)).is_none());
        assert!(adopt_inherited_listener_from(314, &target_a, Some("13"), Some(target_a_str)).is_none());
        assert!(adopt_inherited_listener_from(314, &target_a, Some("0"), Some(target_a_str)).is_none());
        assert!(adopt_inherited_listener_from(314, &target_a, None, Some(target_a_str)).is_none());
        // SAFETY: closing isolated slot 314 after negative checks.
        unsafe { close(314); }

        // Fallback bind creates parent dir if needed, binds socket, and sets mode 0o666.
        let fallback_sock = dir.join("nested/fallback.sock");
        let fallback_str = fallback_sock.to_str().unwrap();
        let (_bound, origin) =
            adopt_or_bind_listener_from(313, &fallback_sock, Some("1"), Some(fallback_str)).unwrap();
        assert_eq!(origin, Origin::Bound);
        assert_eq!(
            std::fs::metadata(&fallback_sock).unwrap().permissions().mode() & 0o777,
            0o666
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_priority_lease_rejects_zero_u0_uid_and_oversized_uid_lists() {
        let mock = Arc::new(Mutex::new(MockSched::default()));
        let mut st = GpuPriorityState::new(Box::new(SharedMock(Arc::clone(&mock))));
        let t0 = Instant::now();

        assert_eq!(
            st.set_priority_lease(1, 1, 0, vec![50002], vec![50004], 5_000, t0),
            FrescodReply::Denied {
                reason: "u0_uid must be non-zero".into(),
            }
        );
        assert!(!mock.lock().unwrap().lease_active);

        let too_many_u1: Vec<u32> = (1..=(MAX_UIDS_PER_TIER as u32 + 1)).collect();
        assert_eq!(
            st.set_priority_lease(1, 2, 50001, too_many_u1, vec![], 5_000, t0),
            FrescodReply::Denied {
                reason: "too many uids in gpu priority lease".into(),
            }
        );
        assert!(!mock.lock().unwrap().lease_active);

        let too_many_workers: Vec<u32> = (1..=(MAX_UIDS_PER_TIER as u32 + 1)).collect();
        assert_eq!(
            st.set_priority_lease(1, 3, 50001, vec![], too_many_workers, 5_000, t0),
            FrescodReply::Denied {
                reason: "too many uids in gpu priority lease".into(),
            }
        );
        assert!(!mock.lock().unwrap().lease_active);

        let exact_cap: Vec<u32> = (10_000..10_000 + MAX_UIDS_PER_TIER as u32).collect();
        assert!(matches!(
            st.set_priority_lease(1, 4, 50001, exact_cap.clone(), exact_cap, 5_000, t0),
            FrescodReply::GpuPriorityOk { lease_id: 4, .. }
        ));
    }

    #[test]
    fn active_conn_guard_caps_at_max_connections_and_releases_on_drop() {
        let counter = AtomicUsize::new(0);
        let mut guards = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            guards.push(
                try_acquire_conn_slot(&counter).expect("slot below MAX_CONNECTIONS should succeed"),
            );
        }
        assert_eq!(counter.load(Ordering::Acquire), MAX_CONNECTIONS);
        assert!(try_acquire_conn_slot(&counter).is_none());
        assert_eq!(counter.load(Ordering::Acquire), MAX_CONNECTIONS);

        // Normal drop frees one slot immediately.
        guards.pop();
        assert_eq!(counter.load(Ordering::Acquire), MAX_CONNECTIONS - 1);

        // Unwinding drop (simulating a panicked handler thread) also frees the slot.
        let panicking_guard = try_acquire_conn_slot(&counter).expect("freed slot reacquirable");
        assert_eq!(counter.load(Ordering::Acquire), MAX_CONNECTIONS);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = panicking_guard;
            panic!("simulated handler panic");
        }));
        assert!(res.is_err());
        assert_eq!(counter.load(Ordering::Acquire), MAX_CONNECTIONS - 1);

        guards.clear();
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }

    #[test]
    fn set_display_blank_json_roundtrip_and_query_idle_ms() {
        for req in [
            FrescodRequest::SetDisplayBlank { blank: true },
            FrescodRequest::SetDisplayBlank { blank: false },
            FrescodRequest::QueryIdleMs,
        ] {
            let enc = req.to_json_bytes();
            assert_eq!(FrescodRequest::from_json_bytes(&enc), Ok(req));
        }
        for rep in [
            FrescodReply::DisplayBlankOk { blank: true },
            FrescodReply::DisplayBlankOk { blank: false },
            FrescodReply::IdleMs {
                idle_ms: 42_500,
                blanked: true,
            },
        ] {
            let enc = rep.to_json_bytes();
            assert_eq!(FrescodReply::from_json_bytes(&enc), Ok(rep));
        }
    }

    #[test]
    fn forced_blank_overrides_inhibit_and_clears_on_user_activity() {
        let t0 = Instant::now();
        let mut st = KeepScreenOnState::new(Some(Duration::from_secs(60)), t0);
        assert!(matches!(
            st.acquire_or_refresh(1, 1, 10_000, t0),
            FrescodReply::LeaseOk { .. }
        ));
        assert!(!st.should_blank(t0));

        st.set_forced_blank(true, t0);
        assert!(st.should_blank(t0), "forced blank must apply even while inhibited");

        let t1 = t0 + Duration::from_millis(250);
        assert_eq!(st.idle_ms(t1), 250);
        st.note_user_activity(t1);
        assert!(!st.should_blank(t1), "user activity clears forced blank");
        assert_eq!(st.idle_ms(t1), 0);
    }

    #[test]
    fn set_forced_blank_false_bumps_resume_generation_even_when_unblanked() {
        let t0 = Instant::now();
        let mut st = KeepScreenOnState::new(Some(Duration::from_secs(60)), t0);
        let g0 = st.resume_generation();
        st.set_forced_blank(true, t0);
        assert_eq!(st.resume_generation(), g0, "blanking must not bump resume_gen");
        st.set_forced_blank(false, t0);
        let g1 = st.resume_generation();
        assert_eq!(g1, g0 + 1);
        // Repeated wake after suspend when already unblanked still forces a repaint.
        st.set_forced_blank(false, t0);
        assert_eq!(st.resume_generation(), g1 + 1);
    }
}
