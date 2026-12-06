//! Installed revisions, security findings and update consent come from Opifex.
//! Live kernel & kmod patching status is read-only from `atrium-liveupd`
//! (`/atrium/sockets/liveupd/liveupd.sock` -> `/var/db/atrium/liveupd/status.json`)
//! with `klpctl status --json` fallback, bounded to `MAX_LIVE_STATUS_BYTES` (16 KiB).

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atrium_chrome::truncate_to_width;
use opifex::{
    health::AppStatus,
    proto::{self, Request, Response},
};
use pergola::{
    geom::{Axis, Rect},
    layout::FlexStyle,
    node::Node,
    theme::{font, type_size, Weight},
    view::{Ctx, Draw},
    widgets::{phosphor as ph, ScrollView},
    Color, TextStyle,
};

use crate::view::{button, card, em, icon, rect, text, width, CuriaView, Look};

/// Default read-only Unix stream socket served by `atrium-liveupd`.
pub const DEFAULT_LIVEUPD_SOCK_PATH: &str = "/atrium/sockets/liveupd/liveupd.sock";
/// Default atomic status snapshot written by `atrium-liveupd`.
pub const DEFAULT_LIVEUPD_STATUS_PATH: &str = "/var/db/atrium/liveupd/status.json";
/// Fallback CLI binary when `atrium-liveupd` is unavailable.
pub const DEFAULT_KLPCTL_BIN: &str = "klpctl";
/// Hard upper bound on live-update status payloads (`16 KiB`).
pub const MAX_LIVE_STATUS_BYTES: usize = 16 * 1024;

const SOCK_READ_TIMEOUT_MS: u64 = 300;
const MAX_JSON_DEPTH: usize = 8;
const MAX_JSON_ITEMS: usize = 64;
const MAX_JSON_STRING_BYTES: usize = 512;
const MAX_JSON_NODES: usize = 1024;

static LIVE_UPDATE_CACHE: RwLock<Option<LiveUpdateState>> = RwLock::new(None);
static OS_UPDATE_CACHE: RwLock<Option<opifex::updates::OsUpdate>> = RwLock::new(None);

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ActivePatchInfo {
    pub name: String,
    pub target: String,
    pub epoch: u64,
    pub key_id: String,
    pub key_role: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HotswappedKmodInfo {
    pub name: String,
    pub epoch: u64,
    pub key_id: String,
    pub key_role: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct LiveUpdateStatus {
    pub schema_version: u32,
    pub klp_enabled: bool,
    pub verifier_registered: bool,
    pub require_sig: bool,
    pub klp_active: bool,
    pub active_count: u32,
    pub min_epoch: u64,
    pub active_epoch: u64,
    pub transitions_ok: u32,
    pub transitions_timeout: u32,
    pub active_patches: Vec<ActivePatchInfo>,
    pub hotswapped_kmods: Vec<HotswappedKmodInfo>,
    pub reloaded_services: Vec<String>,
    pub reboot_required: bool,
    pub reboot_reason: String,
    pub ab_active_slot: Option<String>,
    pub ab_pending_slot: Option<String>,
    pub ab_last_failed_slot: Option<String>,
    pub ab_staged_release: Option<String>,
    pub cas_delta_target_bytes: Option<u64>,
    pub cas_delta_reused_bytes: Option<u64>,
    pub cas_delta_wire_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveUpdateAction {
    RestartToComplete,
    ApplyLivePatch,
    CheckLiveUpdates,
}

impl LiveUpdateAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::RestartToComplete => "Restart to complete",
            Self::ApplyLivePatch => "Apply live patch",
            Self::CheckLiveUpdates => "Check for live updates",
        }
    }

    pub fn status_message(self) -> &'static str {
        match self {
            Self::RestartToComplete => "Restart requested to complete the pending system update.",
            Self::ApplyLivePatch => "Applying pending live kernel patch…",
            Self::CheckLiveUpdates => "Checking for live updates…",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum LiveUpdateState {
    #[default]
    Unavailable,
    Degraded(String),
    Ready(LiveUpdateStatus),
}

#[derive(Clone, Default)]
pub struct Page {
    pub rows: Vec<AppStatus>,
    pub status: String,
    pub review: Option<String>,
    pub busy: bool,
    pub live_update: Option<LiveUpdateState>,
    pub pending_klp_count: usize,
    pub live_action: Option<LiveUpdateAction>,
    pub available_os_update: Option<opifex::updates::OsUpdate>,
}

impl Page {
    /// Returns the explicit live-update state if set (e.g. by tests), or the
    /// latest state cached by background [`load()`] polling.
    pub fn effective_live_state(&self) -> Option<LiveUpdateState> {
        if let Some(ref st) = self.live_update {
            return Some(st.clone());
        }
        LIVE_UPDATE_CACHE.read().ok().and_then(|g| g.clone())
    }

    /// Returns an explicitly populated available OS update or the latest cached
    /// `"available"` entry from [`load()`] polling (`Request::OsList`).
    pub fn effective_os_update(&self) -> Option<opifex::updates::OsUpdate> {
        if let Some(ref osu) = self.available_os_update {
            return Some(osu.clone());
        }
        OS_UPDATE_CACHE.read().ok().and_then(|g| g.clone())
    }

    /// Concise status bar summary for `Which::AppUpdates`.
    pub fn status_bar_summary(&self, app_count: usize, noun: &str) -> String {
        let base = format!("opifex · {app_count} installed {noun}");
        match self.effective_live_state() {
            Some(LiveUpdateState::Ready(st)) if st.reboot_required => {
                if let Some(ref slot) = st.ab_active_slot {
                    format!("{base} · Restart required · Slot {slot}")
                } else {
                    format!("{base} · Restart required")
                }
            }
            Some(LiveUpdateState::Ready(st)) if is_live_patched(&st) => {
                let epoch = st.active_epoch.max(st.min_epoch);
                if let Some(ref slot) = st.ab_active_slot {
                    format!("{base} · Live-patched (epoch {epoch}) · Slot {slot}")
                } else {
                    format!("{base} · Live-patched (epoch {epoch})")
                }
            }
            Some(LiveUpdateState::Ready(st)) if st.klp_enabled => {
                if let Some(ref slot) = st.ab_active_slot {
                    format!("{base} · Kernel live-patch ready · Slot {slot}")
                } else {
                    format!("{base} · Kernel live-patch ready")
                }
            }
            Some(LiveUpdateState::Ready(st)) => {
                if let Some(ref slot) = st.ab_active_slot {
                    format!("{base} · Slot {slot}")
                } else {
                    base
                }
            }
            _ => base,
        }
    }
}

fn is_live_patched(st: &LiveUpdateStatus) -> bool {
    !st.reboot_required
        && (st.klp_active
            || st.active_count > 0
            || !st.active_patches.is_empty()
            || !st.hotswapped_kmods.is_empty())
}

/// Fail-closed check that `"boot"`-key signature verification is active and
/// every active KLP patch and hot-swapped kmod carries `key_role == "boot"`.
pub fn is_boot_key_verified(st: &LiveUpdateStatus) -> bool {
    if !st.require_sig || !st.verifier_registered {
        return false;
    }
    let has_klp = st.klp_active || st.active_count > 0 || !st.active_patches.is_empty();
    let has_kmods = !st.hotswapped_kmods.is_empty();
    let klp_ok = !has_klp || st.active_patches.iter().all(|p| p.key_role == "boot");
    let kmod_ok = !has_kmods || st.hotswapped_kmods.iter().all(|k| k.key_role == "boot");
    klp_ok && kmod_ok
}

pub fn load() -> Result<Vec<AppStatus>, String> {
    let live = probe_live_update_status();
    if let Ok(mut guard) = LIVE_UPDATE_CACHE.write() {
        *guard = Some(live);
    }
    let avail_os = match proto::ask(&Request::OsList) {
        Ok(Response::OsUpdates {
            updates: os_rows, ..
        }) => os_rows.into_iter().find(|r| r.status == "available"),
        _ => None,
    };
    if let Ok(mut guard) = OS_UPDATE_CACHE.write() {
        *guard = avail_os;
    }
    let mut rows = Vec::new();
    let mut after = String::new();
    for _ in 0..256 {
        match proto::ask(&Request::AppUpdates {
            after: after.clone(),
        })? {
            Response::AppUpdates { rows: page } if page.len() <= 16 => {
                for row in &page {
                    if row.id <= after {
                        return Err("Invalid update page order".into());
                    }
                    after.clone_from(&row.id);
                }
                let done = page.len() < 16;
                rows.extend(page);
                if done {
                    rows.sort_by_key(|r| !r.attention);
                    return Ok(rows);
                }
            }
            Response::Error { message } => return Err(message),
            _ => return Err("Unexpected App updates response".into()),
        }
    }
    Err("App list exceeds the supported page limit".into())
}

pub fn review(id: &str) -> Result<String, String> {
    match opifex_sheet::install(id).map_err(|e| e.to_string())? {
        opifex_sheet::Answer::Installed => Ok("Update installed".into()),
        opifex_sheet::Answer::Declined => Ok("Update deferred".into()),
        opifex_sheet::Answer::Failed { why } => Err(why),
        _ => Err("Unexpected install sheet reply".into()),
    }
}

/// Probe live-update status from the default `atrium-liveupd` socket, snapshot
/// file, or `klpctl status --json` fallback. Never panics; degrades gracefully
/// on macOS or non-KLP hosts.
pub fn probe_live_update_status() -> LiveUpdateState {
    probe_live_update_status_with(
        Path::new(DEFAULT_LIVEUPD_SOCK_PATH),
        Path::new(DEFAULT_LIVEUPD_STATUS_PATH),
        DEFAULT_KLPCTL_BIN,
    )
}

/// Probe live-update status from explicit endpoints (used by unit tests).
pub fn probe_live_update_status_with(
    sock_path: &Path,
    snapshot_path: &Path,
    klpctl_bin: &str,
) -> LiveUpdateState {
    match read_liveupd_socket(sock_path) {
        Ok(Some(bytes)) => {
            return match parse_live_update_status_json(&bytes) {
                Ok(st) => LiveUpdateState::Ready(st),
                Err(why) => LiveUpdateState::Degraded(why),
            };
        }
        Ok(None) => {}
        Err(why) => return LiveUpdateState::Degraded(why),
    }

    match read_bounded_regular_file(snapshot_path) {
        Ok(Some(bytes)) => {
            return match parse_live_update_status_json(&bytes) {
                Ok(st) => LiveUpdateState::Ready(st),
                Err(why) => LiveUpdateState::Degraded(why),
            };
        }
        Ok(None) => {}
        Err(why) => return LiveUpdateState::Degraded(why),
    }

    match read_klpctl_status(klpctl_bin) {
        Ok(Some(bytes)) => match parse_klpctl_status_json(&bytes) {
            Ok(st) => LiveUpdateState::Ready(st),
            Err(why) => LiveUpdateState::Degraded(why),
        },
        Ok(None) => LiveUpdateState::Unavailable,
        Err(why) => LiveUpdateState::Degraded(why),
    }
}

fn read_liveupd_socket(sock_path: &Path) -> Result<Option<Vec<u8>>, String> {
    let stream = match UnixStream::connect(sock_path) {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(None);
        }
        Err(_) => return Ok(None),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(SOCK_READ_TIMEOUT_MS)));
    let mut buf = Vec::new();
    stream
        .take(MAX_LIVE_STATUS_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("liveupd socket read failed: {e}"))?;
    if buf.len() > MAX_LIVE_STATUS_BYTES {
        return Err(format!(
            "liveupd socket response exceeds {MAX_LIVE_STATUS_BYTES} bytes"
        ));
    }
    if buf.is_empty() {
        return Ok(None);
    }
    Ok(Some(buf))
}

fn read_bounded_regular_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let lmeta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(format!("could not stat liveupd status: {e}")),
    };
    if lmeta.file_type().is_symlink() {
        return Err("liveupd status snapshot must not be a symlink".into());
    }
    if !lmeta.is_file() {
        return Err("liveupd status snapshot is not a regular file".into());
    }
    if lmeta.len() > MAX_LIVE_STATUS_BYTES as u64 {
        return Err(format!(
            "liveupd status snapshot exceeds {MAX_LIVE_STATUS_BYTES} bytes"
        ));
    }
    let file = File::open(path).map_err(|e| format!("open liveupd status failed: {e}"))?;
    let fmeta = file
        .metadata()
        .map_err(|e| format!("stat liveupd status fd failed: {e}"))?;
    if !fmeta.is_file() || fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
        return Err("liveupd status snapshot changed while opening".into());
    }
    let cap = usize::try_from(lmeta.len()).unwrap_or(MAX_LIVE_STATUS_BYTES);
    let mut buf = Vec::with_capacity(cap.min(MAX_LIVE_STATUS_BYTES));
    file.take(MAX_LIVE_STATUS_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read liveupd status failed: {e}"))?;
    if buf.len() > MAX_LIVE_STATUS_BYTES {
        return Err(format!(
            "liveupd status snapshot exceeds {MAX_LIVE_STATUS_BYTES} bytes"
        ));
    }
    if buf.is_empty() {
        return Err("liveupd status snapshot is empty".into());
    }
    Ok(Some(buf))
}

fn read_klpctl_status(bin: &str) -> Result<Option<Vec<u8>>, String> {
    if bin.is_empty() {
        return Ok(None);
    }
    let mut child = match Command::new(bin)
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(None);
        }
        Err(_) => return Ok(None),
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("klpctl stdout unavailable".into());
    };
    let stderr_handle = child.stderr.take();

    // Drain stdout and stderr concurrently to avoid pipe-buffer deadlocks,
    // and enforce a bounded wait deadline before killing a wedged child.
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout
            .take(MAX_LIVE_STATUS_BYTES as u64 + 1)
            .read_to_end(&mut buf)
            .map(|_| buf)
    });
    let stderr_thread = stderr_handle.map(|stderr| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.take(512).read_to_end(&mut buf);
            buf
        })
    });

    const KLPCTL_WAIT_TIMEOUT: Duration = Duration::from_millis(2000);
    let deadline = std::time::Instant::now() + KLPCTL_WAIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("klpctl timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("klpctl wait failed: {e}"));
            }
        }
    };

    let out = stdout_thread
        .join()
        .map_err(|_| "klpctl stdout reader panicked".to_string())?
        .map_err(|e| format!("klpctl read failed: {e}"))?;
    let err_buf = stderr_thread
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let status = status?;
    if out.len() > MAX_LIVE_STATUS_BYTES {
        return Err(format!(
            "klpctl output exceeds {MAX_LIVE_STATUS_BYTES} bytes"
        ));
    }

    if !status.success() {
        let err_str = String::from_utf8_lossy(&err_buf);
        if err_str.contains("not found") || err_str.contains("permission denied") {
            return Ok(None);
        }
        let cleaned = sanitize_display_text(&err_str, 160);
        return Err(if cleaned.is_empty() {
            format!("klpctl exited with {status}")
        } else {
            cleaned
        });
    }
    if out.is_empty() {
        return Ok(None);
    }
    Ok(Some(out))
}

/// Sanitize peer-supplied text for safe UI rendering (strips control chars and
/// missing-glyph UI symbols, truncates cleanly by char count).
fn sanitize_display_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        if matches!(
            ch,
            '\u{2304}' | '\u{25B8}' | '\u{25BE}' | '\u{25C2}' | '\u{2261}' | '\u{2715}'
        ) {
            continue;
        }
        if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t') && !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            continue;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn short_key_id(id: &str) -> String {
    id.chars().take(12).collect()
}

// ---------------------------------------------------------------------------
// Bounded JSON parser (zero external deps, strict depth/item/string bounds)
// ---------------------------------------------------------------------------

enum JsonVal {
    Null,
    Bool(bool),
    Uint(u64),
    Str(String),
    Array(Vec<JsonVal>),
    Object(Vec<(String, JsonVal)>),
}

struct JsonParser<'a> {
    src: &'a str,
    pos: usize,
    nodes: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            nodes: 0,
        }
    }

    fn bump_node(&mut self) -> Result<(), String> {
        self.nodes = self
            .nodes
            .checked_add(1)
            .ok_or_else(|| "JSON node count overflow".to_string())?;
        if self.nodes > MAX_JSON_NODES {
            return Err("JSON exceeds maximum node budget".into());
        }
        Ok(())
    }

    fn rest(&self) -> &'a str {
        self.src.get(self.pos..).unwrap_or("")
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if matches!(ch, ' ' | '\t' | '\n' | '\r') {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn parse_root(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        let val = self.parse_value(0)?;
        self.skip_ws();
        if self.pos != self.src.len() {
            return Err("trailing characters after JSON value".into());
        }
        Ok(val)
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonVal, String> {
        if depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeds limit".into());
        }
        self.bump_node()?;
        self.skip_ws();
        let Some(ch) = self.peek() else {
            return Err("unexpected end of JSON".into());
        };
        match ch {
            '{' => self.parse_object(depth + 1),
            '[' => self.parse_array(depth + 1),
            '"' => self.parse_string().map(JsonVal::Str),
            't' => self.expect_literal("true", JsonVal::Bool(true)),
            'f' => self.expect_literal("false", JsonVal::Bool(false)),
            'n' => self.expect_literal("null", JsonVal::Null),
            '0'..='9' => self.parse_uint().map(JsonVal::Uint),
            _ => Err("unexpected token in JSON".into()),
        }
    }

    fn expect_literal(&mut self, lit: &str, val: JsonVal) -> Result<JsonVal, String> {
        if self.rest().starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("expected {lit} in JSON"))
        }
    }

    fn parse_uint(&mut self) -> Result<u64, String> {
        let mut val: u64 = 0;
        let mut digits = 0usize;
        let mut leading_zero = false;
        while let Some(ch) = self.peek() {
            if let Some(d) = ch.to_digit(10) {
                if digits == 0 && d == 0 {
                    leading_zero = true;
                } else if leading_zero {
                    return Err("leading zeros not allowed in JSON number".into());
                }
                self.pos += 1;
                val = val
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(u64::from(d)))
                    .ok_or_else(|| "JSON integer overflow".to_string())?;
                digits += 1;
            } else {
                break;
            }
        }
        if digits == 0 {
            return Err("expected integer in JSON".into());
        }
        if matches!(self.peek(), Some('.' | 'e' | 'E')) {
            return Err("floating-point numbers are not supported in status JSON".into());
        }
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.next_char() != Some('"') {
            return Err("expected '\"'".into());
        }
        let mut out = String::new();
        loop {
            let Some(ch) = self.next_char() else {
                return Err("unterminated JSON string".into());
            };
            match ch {
                '"' => return Ok(out),
                '\\' => {
                    let Some(esc) = self.next_char() else {
                        return Err("unterminated JSON escape".into());
                    };
                    let decoded = match esc {
                        '"' => '"',
                        '\\' => '\\',
                        '/' => '/',
                        'b' => '\u{0008}',
                        'f' => '\u{000c}',
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        'u' => {
                            let mut code: u32 = 0;
                            for _ in 0..4 {
                                let Some(h) = self.next_char().and_then(|c| c.to_digit(16)) else {
                                    return Err("invalid \\uXXXX escape in JSON".into());
                                };
                                code = (code << 4) | h;
                            }
                            char::from_u32(code)
                                .ok_or_else(|| "invalid Unicode scalar in JSON".to_string())?
                        }
                        _ => return Err("unsupported JSON escape sequence".into()),
                    };
                    if out.len() + decoded.len_utf8() > MAX_JSON_STRING_BYTES {
                        return Err("JSON string exceeds byte bound".into());
                    }
                    out.push(decoded);
                }
                c if (c as u32) < 0x20 => {
                    return Err("unescaped control character in JSON string".into());
                }
                c => {
                    if out.len() + c.len_utf8() > MAX_JSON_STRING_BYTES {
                        return Err("JSON string exceeds byte bound".into());
                    }
                    out.push(c);
                }
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonVal, String> {
        if self.next_char() != Some('[') {
            return Err("expected '['".into());
        }
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(']') {
            self.next_char();
            return Ok(JsonVal::Array(items));
        }
        loop {
            if items.len() >= MAX_JSON_ITEMS {
                return Err("JSON array exceeds item limit".into());
            }
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.next_char() {
                Some(',') => continue,
                Some(']') => return Ok(JsonVal::Array(items)),
                _ => return Err("expected ',' or ']' in JSON array".into()),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonVal, String> {
        if self.next_char() != Some('{') {
            return Err("expected '{'".into());
        }
        let mut fields: Vec<(String, JsonVal)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some('}') {
            self.next_char();
            return Ok(JsonVal::Object(fields));
        }
        loop {
            if fields.len() >= MAX_JSON_ITEMS {
                return Err("JSON object exceeds field limit".into());
            }
            self.skip_ws();
            let key = self.parse_string()?;
            if fields.iter().any(|(k, _)| k == &key) {
                return Err(format!("duplicate JSON key {key:?}"));
            }
            self.skip_ws();
            if self.next_char() != Some(':') {
                return Err("expected ':' after JSON object key".into());
            }
            let val = self.parse_value(depth)?;
            fields.push((key, val));
            self.skip_ws();
            match self.next_char() {
                Some(',') => continue,
                Some('}') => return Ok(JsonVal::Object(fields)),
                _ => return Err("expected ',' or '}' in JSON object".into()),
            }
        }
    }
}

fn parse_json_object(bytes: &[u8]) -> Result<Vec<(String, JsonVal)>, String> {
    if bytes.len() > MAX_LIVE_STATUS_BYTES {
        return Err(format!(
            "live status JSON exceeds {MAX_LIVE_STATUS_BYTES} bytes"
        ));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "live status JSON is not valid UTF-8".to_string())?;
    let mut parser = JsonParser::new(text.trim());
    match parser.parse_root()? {
        JsonVal::Object(fields) => Ok(fields),
        _ => Err("live status JSON root must be an object".into()),
    }
}

fn expect_bool(val: &JsonVal, key: &str) -> Result<bool, String> {
    match val {
        JsonVal::Bool(b) => Ok(*b),
        _ => Err(format!("JSON field {key:?} must be a boolean")),
    }
}

fn expect_u64(val: &JsonVal, key: &str) -> Result<u64, String> {
    match val {
        JsonVal::Uint(n) => Ok(*n),
        _ => Err(format!("JSON field {key:?} must be an unsigned integer")),
    }
}

fn expect_u32(val: &JsonVal, key: &str) -> Result<u32, String> {
    let n = expect_u64(val, key)?;
    u32::try_from(n).map_err(|_| format!("JSON field {key:?} exceeds u32 range"))
}

fn expect_str(val: &JsonVal, key: &str) -> Result<String, String> {
    match val {
        JsonVal::Str(s) => Ok(sanitize_display_text(s, MAX_JSON_STRING_BYTES)),
        _ => Err(format!("JSON field {key:?} must be a string")),
    }
}

fn expect_opt_slot(val: &JsonVal, key: &str) -> Result<Option<String>, String> {
    match val {
        JsonVal::Null => Ok(None),
        JsonVal::Str(s) => {
            if s.len() > MAX_JSON_STRING_BYTES {
                return Err(format!("JSON field {key:?} exceeds byte bound"));
            }
            let cleaned = sanitize_display_text(s, MAX_JSON_STRING_BYTES);
            if cleaned.is_empty() {
                Ok(None)
            } else if cleaned.eq_ignore_ascii_case("A") {
                Ok(Some("A".into()))
            } else if cleaned.eq_ignore_ascii_case("B") {
                Ok(Some("B".into()))
            } else {
                Err(format!("JSON field {key:?} must be \"A\" or \"B\""))
            }
        }
        _ => Err(format!("JSON field {key:?} must be a string or null")),
    }
}

const MAX_STAGED_RELEASE_BYTES: usize = 128;

fn expect_opt_str(val: &JsonVal, key: &str, max_bytes: usize) -> Result<Option<String>, String> {
    match val {
        JsonVal::Null => Ok(None),
        JsonVal::Str(s) => {
            if s.len() > max_bytes || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(format!("JSON field {key:?} exceeds bound or contains control chars"));
            }
            let cleaned = sanitize_display_text(s, max_bytes);
            if cleaned.is_empty() {
                Ok(None)
            } else {
                Ok(Some(cleaned))
            }
        }
        _ => Err(format!("JSON field {key:?} must be a string or null")),
    }
}

fn expect_opt_u64(val: &JsonVal, key: &str) -> Result<Option<u64>, String> {
    match val {
        JsonVal::Null => Ok(None),
        JsonVal::Uint(n) => Ok(Some(*n)),
        _ => Err(format!("JSON field {key:?} must be an unsigned integer or null")),
    }
}

fn parse_active_patch_obj(val: &JsonVal) -> Result<ActivePatchInfo, String> {
    let JsonVal::Object(fields) = val else {
        return Err("active_patches entry must be an object".into());
    };
    let mut name: Option<String> = None;
    let mut target = String::new();
    let mut epoch: u64 = 0;
    let mut key_id = String::new();
    let mut key_role = String::new();
    for (k, v) in fields {
        match k.as_str() {
            "name" => name = Some(expect_str(v, "name")?),
            "target" => target = expect_str(v, "target")?,
            "epoch" => epoch = expect_u64(v, "epoch")?,
            "key_id" => key_id = expect_str(v, "key_id")?,
            "key_role" => key_role = expect_str(v, "key_role")?,
            _ => {}
        }
    }
    let name = name.filter(|s| !s.is_empty()).ok_or_else(|| {
        "active_patches entry missing non-empty \"name\"".to_string()
    })?;
    Ok(ActivePatchInfo {
        name,
        target,
        epoch,
        key_id,
        key_role,
    })
}

fn parse_hotswapped_kmod_obj(val: &JsonVal) -> Result<HotswappedKmodInfo, String> {
    let JsonVal::Object(fields) = val else {
        return Err("hotswapped_kmods entry must be an object".into());
    };
    let mut name: Option<String> = None;
    let mut epoch: u64 = 0;
    let mut key_id = String::new();
    let mut key_role = String::new();
    for (k, v) in fields {
        match k.as_str() {
            "name" => name = Some(expect_str(v, "name")?),
            "epoch" => epoch = expect_u64(v, "epoch")?,
            "key_id" => key_id = expect_str(v, "key_id")?,
            "key_role" => key_role = expect_str(v, "key_role")?,
            _ => {}
        }
    }
    let name = name.filter(|s| !s.is_empty()).ok_or_else(|| {
        "hotswapped_kmods entry missing non-empty \"name\"".to_string()
    })?;
    Ok(HotswappedKmodInfo {
        name,
        epoch,
        key_id,
        key_role,
    })
}

/// Parse `atrium-liveupd` `LiveUpdateStatus` JSON (`<= 16 KiB`).
pub fn parse_live_update_status_json(bytes: &[u8]) -> Result<LiveUpdateStatus, String> {
    let fields = parse_json_object(bytes)?;
    let mut schema_version: Option<u32> = None;
    let mut klp_enabled: Option<bool> = None;
    let mut verifier_registered: Option<bool> = None;
    let mut require_sig: Option<bool> = None;
    let mut klp_active: Option<bool> = None;
    let mut active_count: Option<u32> = None;
    let mut min_epoch: Option<u64> = None;
    let mut active_epoch: u64 = 0;
    let mut transitions_ok: u32 = 0;
    let mut transitions_timeout: u32 = 0;
    let mut active_patches = Vec::new();
    let mut hotswapped_kmods = Vec::new();
    let mut reloaded_services = Vec::new();
    let mut reboot_required: Option<bool> = None;
    let mut reboot_reason = String::new();
    let mut ab_active_slot: Option<String> = None;
    let mut ab_pending_slot: Option<String> = None;
    let mut ab_last_failed_slot: Option<String> = None;
    let mut ab_staged_release: Option<String> = None;
    let mut cas_delta_target_bytes: Option<u64> = None;
    let mut cas_delta_reused_bytes: Option<u64> = None;
    let mut cas_delta_wire_bytes: Option<u64> = None;

    for (k, v) in &fields {
        match k.as_str() {
            "schema_version" => schema_version = Some(expect_u32(v, "schema_version")?),
            "klp_enabled" => klp_enabled = Some(expect_bool(v, "klp_enabled")?),
            "verifier_registered" => {
                verifier_registered = Some(expect_bool(v, "verifier_registered")?)
            }
            "require_sig" => require_sig = Some(expect_bool(v, "require_sig")?),
            "klp_active" => klp_active = Some(expect_bool(v, "klp_active")?),
            "active_count" => active_count = Some(expect_u32(v, "active_count")?),
            "min_epoch" => min_epoch = Some(expect_u64(v, "min_epoch")?),
            "active_epoch" => active_epoch = expect_u64(v, "active_epoch")?,
            "transitions_ok" => transitions_ok = expect_u32(v, "transitions_ok")?,
            "transitions_timeout" => transitions_timeout = expect_u32(v, "transitions_timeout")?,
            "active_patches" => {
                let JsonVal::Array(items) = v else {
                    return Err("active_patches must be an array".into());
                };
                for item in items {
                    active_patches.push(parse_active_patch_obj(item)?);
                }
            }
            "hotswapped_kmods" => {
                let JsonVal::Array(items) = v else {
                    return Err("hotswapped_kmods must be an array".into());
                };
                for item in items {
                    hotswapped_kmods.push(parse_hotswapped_kmod_obj(item)?);
                }
            }
            "reloaded_services" => {
                let JsonVal::Array(items) = v else {
                    return Err("reloaded_services must be an array".into());
                };
                for item in items {
                    let s = expect_str(item, "reloaded_services[]")?;
                    if !s.is_empty() {
                        reloaded_services.push(s);
                    }
                }
            }
            "reboot_required" => reboot_required = Some(expect_bool(v, "reboot_required")?),
            "reboot_reason" => reboot_reason = expect_str(v, "reboot_reason")?,
            "ab_active_slot" => ab_active_slot = expect_opt_slot(v, "ab_active_slot")?,
            "ab_pending_slot" => ab_pending_slot = expect_opt_slot(v, "ab_pending_slot")?,
            "ab_last_failed_slot" => {
                ab_last_failed_slot = expect_opt_slot(v, "ab_last_failed_slot")?
            }
            "ab_staged_release" => {
                ab_staged_release =
                    expect_opt_str(v, "ab_staged_release", MAX_STAGED_RELEASE_BYTES)?
            }
            "cas_delta_target_bytes" => {
                cas_delta_target_bytes = expect_opt_u64(v, "cas_delta_target_bytes")?
            }
            "cas_delta_reused_bytes" => {
                cas_delta_reused_bytes = expect_opt_u64(v, "cas_delta_reused_bytes")?
            }
            "cas_delta_wire_bytes" => {
                cas_delta_wire_bytes = expect_opt_u64(v, "cas_delta_wire_bytes")?
            }
            _ => {}
        }
    }

    let ver = schema_version.ok_or_else(|| "missing schema_version".to_string())?;
    if ver != 1 {
        return Err(format!("unsupported live status schema_version {ver}"));
    }

    Ok(LiveUpdateStatus {
        schema_version: ver,
        klp_enabled: klp_enabled.ok_or_else(|| "missing klp_enabled".to_string())?,
        verifier_registered: verifier_registered
            .ok_or_else(|| "missing verifier_registered".to_string())?,
        require_sig: require_sig.ok_or_else(|| "missing require_sig".to_string())?,
        klp_active: klp_active.unwrap_or(false),
        active_count: active_count.ok_or_else(|| "missing active_count".to_string())?,
        min_epoch: min_epoch.ok_or_else(|| "missing min_epoch".to_string())?,
        active_epoch,
        transitions_ok,
        transitions_timeout,
        active_patches,
        hotswapped_kmods,
        reloaded_services,
        reboot_required: reboot_required.ok_or_else(|| "missing reboot_required".to_string())?,
        reboot_reason,
        ab_active_slot,
        ab_pending_slot,
        ab_last_failed_slot,
        ab_staged_release,
        cas_delta_target_bytes,
        cas_delta_reused_bytes,
        cas_delta_wire_bytes,
    })
}

/// Parse `klpctl status --json` fallback output (`<= 16 KiB`).
pub fn parse_klpctl_status_json(bytes: &[u8]) -> Result<LiveUpdateStatus, String> {
    let fields = parse_json_object(bytes)?;
    let mut min_epoch: Option<u64> = None;
    let mut active_epoch: u64 = 0;
    let mut active_count: Option<u32> = None;
    let mut transitions_ok: u32 = 0;
    let mut transitions_timeout: u32 = 0;
    let mut require_sig: Option<bool> = None;
    let mut verifier_registered: Option<bool> = None;
    let mut active_name = String::new();
    let mut ab_active_slot: Option<String> = None;
    let mut ab_pending_slot: Option<String> = None;
    let mut ab_last_failed_slot: Option<String> = None;

    for (k, v) in &fields {
        match k.as_str() {
            "min_epoch" => min_epoch = Some(expect_u64(v, "min_epoch")?),
            "active_epoch" => active_epoch = expect_u64(v, "active_epoch")?,
            "active_count" => active_count = Some(expect_u32(v, "active_count")?),
            "transitions_ok" => transitions_ok = expect_u32(v, "transitions_ok")?,
            "transitions_timeout" => transitions_timeout = expect_u32(v, "transitions_timeout")?,
            "require_sig" => require_sig = Some(expect_bool(v, "require_sig")?),
            "verifier_registered" => {
                verifier_registered = Some(expect_bool(v, "verifier_registered")?)
            }
            "active_name" => active_name = expect_str(v, "active_name")?,
            "ab_active_slot" => ab_active_slot = expect_opt_slot(v, "ab_active_slot")?,
            "ab_pending_slot" => ab_pending_slot = expect_opt_slot(v, "ab_pending_slot")?,
            "ab_last_failed_slot" => {
                ab_last_failed_slot = expect_opt_slot(v, "ab_last_failed_slot")?
            }
            _ => {}
        }
    }

    let min_epoch = min_epoch.ok_or_else(|| "klpctl JSON missing min_epoch".to_string())?;
    let active_count =
        active_count.ok_or_else(|| "klpctl JSON missing active_count".to_string())?;
    let require_sig = require_sig.ok_or_else(|| "klpctl JSON missing require_sig".to_string())?;
    let verifier_registered = verifier_registered
        .ok_or_else(|| "klpctl JSON missing verifier_registered".to_string())?;

    let mut active_patches = Vec::new();
    if active_count > 0 && !active_name.is_empty() {
        active_patches.push(ActivePatchInfo {
            name: active_name,
            target: String::new(),
            epoch: active_epoch,
            key_id: String::new(),
            key_role: if require_sig && verifier_registered {
                "boot".into()
            } else {
                String::new()
            },
        });
    }

    Ok(LiveUpdateStatus {
        schema_version: 1,
        klp_enabled: true,
        verifier_registered,
        require_sig,
        klp_active: active_count > 0,
        active_count,
        min_epoch,
        active_epoch,
        transitions_ok,
        transitions_timeout,
        active_patches,
        hotswapped_kmods: Vec::new(),
        reloaded_services: Vec::new(),
        reboot_required: false,
        reboot_reason: String::new(),
        ab_active_slot,
        ab_pending_slot,
        ab_last_failed_slot,
        ..Default::default()
    })
}

// ---------------------------------------------------------------------------
// UI rendering (docs/design/atrium-visual-language.md §17)
// ---------------------------------------------------------------------------

struct BadgeSpec {
    glyph: char,
    label: String,
    fg: Color,
    border: Color,
    bg: Color,
}

fn badge_width(label: &str) -> f32 {
    em(8.0) + 14.0 + em(5.0) + width(label, type_size::XS, Weight::Medium) + em(8.0)
}

fn draw_badge_pill(ctx: &mut Ctx, x: f32, y: f32, b: &BadgeSpec) -> f32 {
    let bw = badge_width(&b.label);
    let bh = em(24.0);
    rect(ctx, x, y, bw, bh, b.border, 6.0);
    rect(
        ctx,
        x + 1.0,
        y + 1.0,
        (bw - 2.0).max(1.0),
        (bh - 2.0).max(1.0),
        b.bg,
        5.0,
    );
    icon(ctx, x + em(8.0), y + (bh - 14.0) / 2.0, b.glyph, 14.0, b.fg);
    text(
        ctx,
        x + em(8.0) + 14.0 + em(5.0),
        y + bh / 2.0,
        &b.label,
        type_size::XS,
        Weight::Medium,
        b.fg,
    );
    bw
}

struct LiveCardView {
    header_glyph: char,
    header_color: Color,
    primary_badge: BadgeSpec,
    secondary_badge: Option<BadgeSpec>,
    ab_badges: Vec<BadgeSpec>,
    headline: String,
    headline_color: Color,
    headline_weight: Weight,
    details: Vec<String>,
    cta: Option<(&'static str, LiveUpdateAction)>,
}

fn build_ab_badges(ctx: &Ctx, st: &LiveUpdateStatus) -> Vec<BadgeSpec> {
    let t = ctx.theme;
    let mut out = Vec::new();
    if let Some(ref slot) = st.ab_active_slot {
        out.push(BadgeSpec {
            glyph: ph::STACK_SIMPLE,
            label: format!("Slot {slot}"),
            fg: t.text_primary(),
            border: t.border_default(),
            bg: t.bg_surface(),
        });
    }
    if let Some(ref pending) = st.ab_pending_slot {
        out.push(BadgeSpec {
            glyph: ph::ARROW_CLOCKWISE,
            label: format!("Trial {pending} pending reboot"),
            fg: t.warning_fg(),
            border: t.accent_mark(),
            bg: t.accent_bg(),
        });
    }
    if st.ab_last_failed_slot.is_some() {
        out.push(BadgeSpec {
            glyph: ph::WARNING,
            label: "Fallback slot active".into(),
            fg: t.warning_fg(),
            border: t.accent_mark(),
            bg: t.accent_bg(),
        });
    }
    out
}

fn format_byte_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_cas_delta_detail(st: &LiveUpdateStatus) -> Option<String> {
    let target = st.cas_delta_target_bytes.filter(|&v| v > 0)?;
    let wire = st.cas_delta_wire_bytes?;
    let reused = st
        .cas_delta_reused_bytes
        .unwrap_or_else(|| target.saturating_sub(wire));
    let pct = (u128::from(reused.min(target)).saturating_mul(100) / u128::from(target)) as u64;
    let rel = st
        .ab_staged_release
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("system image");
    Some(format!(
        "Staged {rel} via CAS delta · downloaded {} of {} ({pct}% reused)",
        format_byte_size(wire),
        format_byte_size(target),
    ))
}

fn append_available_os_update(
    ctx: &Ctx,
    state: &Page,
    ab_badges: &mut Vec<BadgeSpec>,
    details: &mut Vec<String>,
) {
    let Some(osu) = state.effective_os_update() else {
        return;
    };
    if osu.status != "available" {
        return;
    }
    let t = ctx.theme;
    ab_badges.push(BadgeSpec {
        glyph: ph::DOWNLOAD_SIMPLE,
        label: "OS update available".into(),
        fg: t.warning_fg(),
        border: t.accent_mark(),
        bg: t.accent_bg(),
    });
    let rel = sanitize_display_text(&osu.release, 64);
    let transport = if osu.has_cas_delta {
        "CAS delta"
    } else {
        "full bundle"
    };
    details.push(format!(
        "System update {rel} available ({transport}) · run opifex os-apply"
    ));
}

fn build_live_cta(state: &Page, st: &LiveUpdateStatus) -> Option<(&'static str, LiveUpdateAction)> {
    if st.reboot_required {
        Some((
            LiveUpdateAction::RestartToComplete.label(),
            LiveUpdateAction::RestartToComplete,
        ))
    } else if st.klp_enabled {
        let action = if state.pending_klp_count > 0 {
            LiveUpdateAction::ApplyLivePatch
        } else {
            LiveUpdateAction::CheckLiveUpdates
        };
        Some((action.label(), action))
    } else {
        None
    }
}

fn build_live_card(ctx: &Ctx, state: &Page) -> LiveCardView {
    let t = ctx.theme;
    let effective = state.effective_live_state();
    match effective {
        None if state.busy => LiveCardView {
            header_glyph: ph::INFO,
            header_color: t.text_secondary(),
            primary_badge: BadgeSpec {
                glyph: ph::ARROWS_CLOCKWISE,
                label: "Checking…".into(),
                fg: t.text_secondary(),
                border: t.border_default(),
                bg: t.bg_surface(),
            },
            secondary_badge: None,
            ab_badges: Vec::new(),
            headline: "Reading live kernel patching status…".into(),
            headline_color: t.text_secondary(),
            headline_weight: Weight::Regular,
            details: Vec::new(),
            cta: None,
        },
        None | Some(LiveUpdateState::Unavailable) => LiveCardView {
            header_glyph: ph::INFO,
            header_color: t.text_secondary(),
            primary_badge: BadgeSpec {
                glyph: ph::INFO,
                label: "Unavailable on this host".into(),
                fg: t.text_secondary(),
                border: t.border_default(),
                bg: t.bg_surface(),
            },
            secondary_badge: None,
            ab_badges: Vec::new(),
            headline: "Live kernel patching is not active on this host.".into(),
            headline_color: t.text_secondary(),
            headline_weight: Weight::Regular,
            details: Vec::new(),
            cta: None,
        },
        Some(LiveUpdateState::Degraded(reason)) => LiveCardView {
            header_glyph: ph::SHIELD_WARNING,
            header_color: t.warning_fg(),
            primary_badge: BadgeSpec {
                glyph: ph::WARNING,
                label: "Status unavailable".into(),
                fg: t.warning_fg(),
                border: t.accent_mark(),
                bg: t.accent_bg(),
            },
            secondary_badge: None,
            ab_badges: Vec::new(),
            headline: if reason.is_empty() {
                "Could not verify live-update status.".into()
            } else {
                reason
            },
            headline_color: t.text_secondary(),
            headline_weight: Weight::Regular,
            details: Vec::new(),
            cta: Some((
                LiveUpdateAction::CheckLiveUpdates.label(),
                LiveUpdateAction::CheckLiveUpdates,
            )),
        },
        Some(LiveUpdateState::Ready(st)) if st.reboot_required => {
            let reason = if st.reboot_reason.is_empty() {
                "A pending base system update requires a restart to take effect.".into()
            } else {
                st.reboot_reason.clone()
            };
            let patch_noun = if st.active_count == 1 {
                "patch"
            } else {
                "patches"
            };
            let detail = format!(
                "Epoch {} · {} active live {} · Restart your computer when ready",
                st.min_epoch, st.active_count, patch_noun
            );
            let mut details = vec![detail];
            if let Some(cas_detail) = format_cas_delta_detail(&st) {
                details.push(cas_detail);
            }
            let secondary_badge = if is_boot_key_verified(&st) {
                Some(BadgeSpec {
                    glyph: ph::SHIELD_CHECK,
                    label: "Verified \"boot\" key".into(),
                    fg: t.success_fg(),
                    border: t.border_strong(),
                    bg: t.bg_surface(),
                })
            } else if st.klp_active
                || st.active_count > 0
                || !st.active_patches.is_empty()
                || !st.hotswapped_kmods.is_empty()
            {
                Some(BadgeSpec {
                    glyph: ph::SHIELD_WARNING,
                    label: "Signature unverified".into(),
                    fg: t.warning_fg(),
                    border: t.accent_mark(),
                    bg: t.accent_bg(),
                })
            } else {
                None
            };
            let ab_badges = build_ab_badges(ctx, &st);
            let cta = build_live_cta(state, &st);
            LiveCardView {
                header_glyph: ph::WARNING,
                header_color: t.warning_fg(),
                primary_badge: BadgeSpec {
                    glyph: ph::ARROW_CLOCKWISE,
                    label: "Restart required".into(),
                    fg: t.warning_fg(),
                    border: t.accent_mark(),
                    bg: t.accent_bg(),
                },
                secondary_badge,
                ab_badges,
                headline: reason,
                headline_color: t.text_primary(),
                headline_weight: Weight::Medium,
                details,
                cta,
            }
        }
        Some(LiveUpdateState::Ready(st)) if is_live_patched(&st) => {
            let patch_count = st.active_patches.len().max(st.active_count as usize);
            let patch_noun = if patch_count == 1 {
                "patch"
            } else {
                "patches"
            };
            let kmod_count = st.hotswapped_kmods.len();
            let kmod_noun = if kmod_count == 1 {
                "module"
            } else {
                "modules"
            };
            let epoch = st.active_epoch.max(st.min_epoch);
            let headline = if kmod_count > 0 && patch_count > 0 {
                format!(
                    "Epoch {epoch} (min {}) · {patch_count} active {patch_noun} · {kmod_count} hot-swapped {kmod_noun}",
                    st.min_epoch
                )
            } else if kmod_count > 0 {
                format!(
                    "Epoch {epoch} (min {}) · {kmod_count} hot-swapped {kmod_noun}",
                    st.min_epoch
                )
            } else {
                format!(
                    "Epoch {epoch} (min {}) · {patch_count} active {patch_noun}",
                    st.min_epoch
                )
            };

            let boot_verified = is_boot_key_verified(&st);
            let secondary_badge = Some(if boot_verified {
                BadgeSpec {
                    glyph: ph::SHIELD_CHECK,
                    label: "Verified \"boot\" key".into(),
                    fg: t.success_fg(),
                    border: t.border_strong(),
                    bg: t.bg_surface(),
                }
            } else {
                BadgeSpec {
                    glyph: ph::SHIELD_WARNING,
                    label: "Signature unverified".into(),
                    fg: t.warning_fg(),
                    border: t.accent_mark(),
                    bg: t.accent_bg(),
                }
            });

            let mut details = Vec::new();
            for p in st.active_patches.iter().take(2) {
                let target = if p.target.is_empty() {
                    "kernel/kmod"
                } else {
                    p.target.as_str()
                };
                let key_note = if p.key_id.is_empty() {
                    String::new()
                } else {
                    format!(" · key {}", short_key_id(&p.key_id))
                };
                details.push(format!(
                    "Patch {}: target {target} · epoch {}{}",
                    p.name, p.epoch, key_note
                ));
            }
            for k in st.hotswapped_kmods.iter().take(2) {
                if details.len() >= 3 {
                    break;
                }
                let key_note = if k.key_id.is_empty() {
                    String::new()
                } else {
                    format!(" · key {}", short_key_id(&k.key_id))
                };
                details.push(format!(
                    "Module {}: hot-swapped · epoch {}{}",
                    k.name, k.epoch, key_note
                ));
            }
            if !st.reloaded_services.is_empty() && details.len() < 4 {
                details.push(format!(
                    "Reloaded services: {}",
                    st.reloaded_services.join(", ")
                ));
            }

            let mut ab_badges = build_ab_badges(ctx, &st);
            append_available_os_update(ctx, state, &mut ab_badges, &mut details);
            let cta = build_live_cta(state, &st);
            LiveCardView {
                header_glyph: if boot_verified {
                    ph::SHIELD_CHECK
                } else {
                    ph::SHIELD_WARNING
                },
                header_color: if boot_verified {
                    t.success_fg()
                } else {
                    t.warning_fg()
                },
                primary_badge: BadgeSpec {
                    glyph: ph::CHECK_CIRCLE,
                    label: "Live-patched (no reboot needed)".into(),
                    fg: t.success_fg(),
                    border: t.border_strong(),
                    bg: t.bg_surface(),
                },
                secondary_badge,
                ab_badges,
                headline,
                headline_color: t.text_primary(),
                headline_weight: Weight::Medium,
                details,
                cta,
            }
        }
        Some(LiveUpdateState::Ready(st)) if st.klp_enabled => {
            let vstate = if st.verifier_registered {
                "verifier active"
            } else {
                "verifier inactive"
            };
            let sstate = if is_boot_key_verified(&st) {
                "boot-key verified"
            } else {
                "signature unverified"
            };
            let headline = format!(
                "Min epoch {} · {vstate} · {} pending · {sstate}",
                st.min_epoch, state.pending_klp_count
            );
            let mut details = Vec::new();
            if !st.reloaded_services.is_empty() {
                details.push(format!(
                    "Reloaded services: {}",
                    st.reloaded_services.join(", ")
                ));
            }
            let secondary_badge = is_boot_key_verified(&st).then(|| BadgeSpec {
                glyph: ph::SHIELD_CHECK,
                label: "Verified \"boot\" key".into(),
                fg: t.success_fg(),
                border: t.border_strong(),
                bg: t.bg_surface(),
            });
            let mut ab_badges = build_ab_badges(ctx, &st);
            append_available_os_update(ctx, state, &mut ab_badges, &mut details);
            let cta = build_live_cta(state, &st);
            LiveCardView {
                header_glyph: if st.verifier_registered {
                    ph::SHIELD_CHECK
                } else {
                    ph::CHECK_CIRCLE
                },
                header_color: if st.verifier_registered {
                    t.success_fg()
                } else {
                    t.text_secondary()
                },
                primary_badge: BadgeSpec {
                    glyph: ph::CHECK_CIRCLE,
                    label: "Kernel live-patch ready".into(),
                    fg: t.success_fg(),
                    border: t.border_strong(),
                    bg: t.bg_surface(),
                },
                secondary_badge,
                ab_badges,
                headline,
                headline_color: t.text_secondary(),
                headline_weight: Weight::Regular,
                details,
                cta,
            }
        }
        Some(LiveUpdateState::Ready(st)) => {
            let mut ab_badges = build_ab_badges(ctx, &st);
            let mut details = Vec::new();
            append_available_os_update(ctx, state, &mut ab_badges, &mut details);
            LiveCardView {
                header_glyph: ph::INFO,
                header_color: t.text_secondary(),
                primary_badge: BadgeSpec {
                    glyph: ph::INFO,
                    label: "Live patching disabled".into(),
                    fg: t.text_secondary(),
                    border: t.border_default(),
                    bg: t.bg_surface(),
                },
                secondary_badge: None,
                ab_badges,
                headline: "Kernel live patching is disabled in the running kernel.".into(),
                headline_color: t.text_secondary(),
                headline_weight: Weight::Regular,
                details,
                cta: None,
            }
        }
    }
}

fn ab_badge_rows(badges: &[BadgeSpec], max_row_w: f32) -> usize {
    if badges.is_empty() {
        return 0;
    }
    let mut rows = 1usize;
    let mut row_w = 0.0f32;
    for b in badges {
        let bw = badge_width(&b.label);
        let gap = if row_w > 0.0 { em(8.0) } else { 0.0 };
        if row_w > 0.0 && row_w + gap + bw > max_row_w {
            rows += 1;
            row_w = bw;
        } else {
            row_w += gap + bw;
        }
    }
    rows
}

impl CuriaView {
    pub(crate) fn live_update_section(&self, ctx: &mut Ctx, x: f32, w: f32, y: &mut f32) {
        let state = self.updates.get_cloned();
        let vm = build_live_card(ctx, &state);
        let t = ctx.theme;

        let title = "Bootless Updates";
        let title_w = width(title, type_size::MD, Weight::Semibold);
        let b1_w = badge_width(&vm.primary_badge.label);
        let b2_w = vm
            .secondary_badge
            .as_ref()
            .map_or(0.0, |b| em(8.0) + badge_width(&b.label));
        let header_need = em(38.0) + title_w + em(14.0) + b1_w + b2_w + em(16.0);
        let wrap_badges = header_need > w;
        let wrap_second_row = wrap_badges
            && vm
                .secondary_badge
                .as_ref()
                .is_some_and(|b2| em(16.0) + b1_w + em(8.0) + badge_width(&b2.label) + em(16.0) > w);

        let max_text_w = (w - em(32.0)).max(em(120.0));
        let ab_rows = ab_badge_rows(&vm.ab_badges, max_text_w);

        let mut card_h = em(42.0);
        if wrap_badges {
            card_h += em(30.0);
        }
        if wrap_second_row {
            card_h += em(28.0);
        }
        card_h += em(22.0); // headline
        card_h += em(18.0) * vm.details.len() as f32;
        card_h += em(30.0) * ab_rows as f32;
        if vm.cta.is_some() {
            card_h += em(38.0);
        }
        card_h += em(12.0);

        card(ctx, x, *y, w, card_h);
        icon(
            ctx,
            x + em(16.0),
            *y + em(14.0),
            vm.header_glyph,
            16.0,
            vm.header_color,
        );
        text(
            ctx,
            x + em(38.0),
            *y + em(22.0),
            title,
            type_size::MD,
            Weight::Semibold,
            t.text_primary(),
        );

        let mut cur_y = *y + em(42.0);
        if wrap_badges {
            let mut bx = x + em(16.0);
            bx += draw_badge_pill(ctx, bx, *y + em(38.0), &vm.primary_badge) + em(8.0);
            if let Some(ref b2) = vm.secondary_badge {
                if wrap_second_row {
                    draw_badge_pill(ctx, x + em(16.0), *y + em(66.0), b2);
                    cur_y += em(28.0);
                } else {
                    draw_badge_pill(ctx, bx, *y + em(38.0), b2);
                }
            }
            cur_y += em(30.0);
        } else {
            let mut bx = x + w - em(16.0);
            if let Some(ref b2) = vm.secondary_badge {
                let w2 = badge_width(&b2.label);
                bx -= w2;
                draw_badge_pill(ctx, bx, *y + em(10.0), b2);
                bx -= em(8.0);
            }
            bx -= b1_w;
            draw_badge_pill(ctx, bx, *y + em(10.0), &vm.primary_badge);
        }

        let head_style = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: vm.headline_weight,
            color: vm.headline_color,
        };
        let head_disp = truncate_to_width(&vm.headline, &head_style, max_text_w);
        text(
            ctx,
            x + em(16.0),
            cur_y + em(8.0),
            &head_disp,
            type_size::SM,
            vm.headline_weight,
            vm.headline_color,
        );
        cur_y += em(22.0);

        let detail_style = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: t.text_secondary(),
        };
        for d in &vm.details {
            let disp = truncate_to_width(d, &detail_style, max_text_w);
            text(
                ctx,
                x + em(16.0),
                cur_y + em(7.0),
                &disp,
                type_size::XS,
                Weight::Regular,
                t.text_secondary(),
            );
            cur_y += em(18.0);
        }

        if !vm.ab_badges.is_empty() {
            let mut bx = x + em(16.0);
            let mut row_w = 0.0f32;
            for b in &vm.ab_badges {
                let bw = badge_width(&b.label);
                let gap = if row_w > 0.0 { em(8.0) } else { 0.0 };
                if row_w > 0.0 && row_w + gap + bw > max_text_w {
                    cur_y += em(30.0);
                    bx = x + em(16.0);
                    row_w = 0.0;
                } else if row_w > 0.0 {
                    bx += gap;
                    row_w += gap;
                }
                draw_badge_pill(ctx, bx, cur_y, b);
                bx += bw;
                row_w += bw;
            }
            cur_y += em(30.0);
        }

        if let Some((cta_label, action)) = vm.cta {
            let page = self.updates.clone();
            button(
                ctx,
                x + em(16.0),
                cur_y + em(4.0),
                cta_label,
                Look::Primary,
                !state.busy,
                move || {
                    let mut s = page.get_cloned();
                    s.live_action = Some(action);
                    s.status = action.status_message().into();
                    page.set(s);
                },
            );
        }

        *y += card_h + em(14.0);
    }

    pub(crate) fn app_updates(&self, ctx: &mut Ctx, x: f32, w: f32, y0: f32, y_end: f32) {
        let t = ctx.theme;
        let state = self.updates.get_cloned();
        let mut y_hdr = y0 + em(18.0);
        text(
            ctx,
            x,
            y_hdr + em(12.0),
            "App updates",
            type_size::MD,
            Weight::Semibold,
            t.text_primary(),
        );
        y_hdr += em(32.0);

        self.live_update_section(ctx, x, w, &mut y_hdr);

        let status = if !state.status.is_empty() {
            state.status.as_str()
        } else if state.busy {
            "Checking…"
        } else if state.rows.is_empty() {
            "No installed apps"
        } else {
            ""
        };
        if !status.is_empty() {
            text(
                ctx,
                x,
                y_hdr + em(10.0),
                status,
                type_size::SM,
                Weight::Regular,
                t.text_secondary(),
            );
            y_hdr += em(26.0);
        }
        let page = self.updates.clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let content = Draw(move |ctx: &mut Ctx| {
            let t = ctx.theme;
            let height: f32 = state
                .rows
                .iter()
                .map(|r| em(96.0 + 22.0 * r.notes.len() as f32))
                .sum();
            let group = ctx.push(Node::stack(
                Axis::Vertical,
                Rect::new(0.0, 0.0, w, height),
                0.0,
            ));
            ctx.set_flex(
                group,
                FlexStyle {
                    free: true,
                    ..Default::default()
                },
            );
            let mut y = em(2.0);
            for row in &state.rows {
                let rh = em(86.0 + 22.0 * row.notes.len() as f32);
                card(ctx, 0.0, y, w, rh);
                let glyph = if row.update.is_some() {
                    ph::CLOUD_ARROW_DOWN
                } else {
                    ph::PACKAGE
                };
                icon(
                    ctx,
                    em(16.0),
                    y + em(16.0),
                    glyph,
                    16.0,
                    if row.update.is_some() {
                        t.accent_fg()
                    } else {
                        t.text_secondary()
                    },
                );
                let mut cy = y + em(22.0);
                text(
                    ctx,
                    em(42.0),
                    cy,
                    &format!("{}  {}", row.id, row.version),
                    type_size::MD,
                    Weight::Semibold,
                    t.text_primary(),
                );
                if let Some(version) = &row.update {
                    let (p, id) = (page.clone(), row.id.clone());
                    let label = format!("Review {version}");
                    let bw = width(&label, type_size::SM, Weight::Medium) + em(24.0);
                    button(
                        ctx,
                        w - bw - em(14.0),
                        y + em(14.0),
                        &label,
                        Look::Secondary,
                        !state.busy,
                        move || {
                            let mut s = p.get_cloned();
                            s.review = Some(id.clone());
                            p.set(s);
                        },
                    );
                }
                cy += em(22.0);
                let publisher = if row.publisher.is_empty() {
                    "Unknown publisher"
                } else {
                    &row.publisher
                };
                text(
                    ctx,
                    em(42.0),
                    cy,
                    &format!("{} · {publisher}", row.source),
                    type_size::SM,
                    Weight::Regular,
                    t.text_secondary(),
                );
                cy += em(22.0);
                let age = |time| {
                    if time == 0 {
                        "never".into()
                    } else {
                        format!("{} min ago", now.saturating_sub(time) / 60)
                    }
                };
                let checked = format!(
                    "Catalog checked {} · Security checked {}",
                    age(row.catalog_check),
                    age(row.last_check)
                );
                text(
                    ctx,
                    em(42.0),
                    cy,
                    &checked,
                    type_size::XS,
                    Weight::Regular,
                    t.text_secondary(),
                );
                for note in &row.notes {
                    cy += em(22.0);
                    text(
                        ctx,
                        em(42.0),
                        cy,
                        note,
                        type_size::SM,
                        Weight::Regular,
                        t.text_primary(),
                    );
                }
                y += rh + em(10.0);
            }
            ctx.pop();
        });
        ScrollView::new(
            self.updates_scroll.clone(),
            Rect::new(x, y_hdr, w, (y_end - y_hdr - em(8.0)).max(0.0)),
            content,
        )
        .backdrop(t.bg_canvas())
        .emit(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "curia-live-upd-test-{}-{}-{n}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_live_update_status_and_klpctl_fallback_with_bounds() {
        let raw = br#"{
            "schema_version": 1,
            "klp_enabled": true,
            "verifier_registered": true,
            "require_sig": true,
            "klp_active": true,
            "active_count": 1,
            "min_epoch": 7,
            "active_epoch": 7,
            "transitions_ok": 4,
            "transitions_timeout": 0,
            "active_patches": [
                {"name": "kern-cve-2026", "target": "kernel", "epoch": 7, "key_id": "abcdef0123456789", "key_role": "boot"}
            ],
            "hotswapped_kmods": [
                {"name": "atrium-gpu-amd", "epoch": 5, "key_id": "fedcba9876543210", "key_role": "boot"}
            ],
            "reloaded_services": ["frescod", "cryptad"],
            "reboot_required": false,
            "reboot_reason": "",
            "ab_active_slot": "A",
            "ab_pending_slot": "B",
            "ab_last_failed_slot": null
        }"#;
        let st = parse_live_update_status_json(raw).unwrap();
        assert!(st.klp_enabled);
        assert!(st.klp_active);
        assert_eq!(st.active_count, 1);
        assert_eq!(st.min_epoch, 7);
        assert_eq!(st.active_patches.len(), 1);
        assert_eq!(st.active_patches[0].name, "kern-cve-2026");
        assert_eq!(st.active_patches[0].target, "kernel");
        assert_eq!(st.active_patches[0].key_role, "boot");
        assert_eq!(st.hotswapped_kmods.len(), 1);
        assert_eq!(st.hotswapped_kmods[0].name, "atrium-gpu-amd");
        assert_eq!(st.reloaded_services, vec!["frescod", "cryptad"]);
        assert!(!st.reboot_required);
        assert_eq!(st.ab_active_slot.as_deref(), Some("A"));
        assert_eq!(st.ab_pending_slot.as_deref(), Some("B"));
        assert_eq!(st.ab_last_failed_slot, None);

        // Fallback slot parsing and invalid/oversized A/B slot rejection.
        let fallback_raw = br#"{"schema_version":1,"klp_enabled":true,"verifier_registered":true,"require_sig":true,"klp_active":false,"active_count":0,"min_epoch":2,"reboot_required":false,"ab_active_slot":"A","ab_last_failed_slot":"B"}"#;
        let fst = parse_live_update_status_json(fallback_raw).unwrap();
        assert_eq!(fst.ab_active_slot.as_deref(), Some("A"));
        assert_eq!(fst.ab_pending_slot, None);
        assert_eq!(fst.ab_last_failed_slot.as_deref(), Some("B"));

        assert!(parse_live_update_status_json(
            br#"{"schema_version":1,"klp_enabled":true,"verifier_registered":true,"require_sig":true,"active_count":0,"min_epoch":0,"reboot_required":false,"ab_active_slot":"C"}"#
        ).is_err());
        let too_long_slot = format!(
            "{{\"schema_version\":1,\"klp_enabled\":true,\"verifier_registered\":true,\"require_sig\":true,\"active_count\":0,\"min_epoch\":0,\"reboot_required\":false,\"ab_active_slot\":\"{}\"}}",
            "A".repeat(MAX_JSON_STRING_BYTES + 1)
        );
        assert!(parse_live_update_status_json(too_long_slot.as_bytes()).is_err());

        // klpctl status --json fallback shape
        let klpctl_raw = br#"{"min_epoch":6,"active_epoch":6,"active_count":1,"transitions_ok":12,"transitions_timeout":0,"require_sig":true,"verifier_registered":true,"active_name":"tessera-vop-close-v1"}"#;
        let kst = parse_klpctl_status_json(klpctl_raw).unwrap();
        assert!(kst.klp_active);
        assert_eq!(kst.active_count, 1);
        assert_eq!(kst.min_epoch, 6);
        assert_eq!(kst.active_patches.len(), 1);
        assert_eq!(kst.active_patches[0].name, "tessera-vop-close-v1");
        assert_eq!(kst.active_patches[0].key_role, "boot");

        // Reject oversized payloads (> 16 KiB)
        let oversized = vec![b' '; MAX_LIVE_STATUS_BYTES + 1];
        assert!(parse_live_update_status_json(&oversized).is_err());
        assert!(parse_klpctl_status_json(&oversized).is_err());

        // Reject unsupported schema_version, deeply nested JSON, duplicate keys, control chars
        assert!(parse_live_update_status_json(
            br#"{"schema_version":2,"klp_enabled":true,"verifier_registered":true,"require_sig":true,"active_count":0,"min_epoch":0,"reboot_required":false}"#
        )
        .is_err());
        assert!(parse_live_update_status_json(b"[[[[[[[[[[[]]]]]]]]]]]").is_err());
        assert!(parse_live_update_status_json(
            br#"{"schema_version":1,"schema_version":1}"#
        )
        .is_err());
        assert!(parse_live_update_status_json(b"{\"bad\":\"\x01\"}").is_err());
    }

    #[test]
    fn bounded_probe_reads_socket_snapshot_and_degrades_gracefully() {
        let dir = temp_dir("probe");
        let missing_sock = dir.join("missing.sock");
        let snap = dir.join("status.json");

        // All missing -> Unavailable (non-KLP / macOS host)
        assert_eq!(
            probe_live_update_status_with(&missing_sock, &snap, "/nonexistent/klpctl-bin"),
            LiveUpdateState::Unavailable
        );

        // Snapshot regular file works
        let snap_json = br#"{"schema_version":1,"klp_enabled":true,"verifier_registered":true,"require_sig":true,"klp_active":false,"active_count":0,"min_epoch":3,"active_epoch":0,"transitions_ok":0,"transitions_timeout":0,"active_patches":[],"hotswapped_kmods":[],"reloaded_services":[],"reboot_required":false,"reboot_reason":""}"#;
        fs::write(&snap, snap_json).unwrap();
        match probe_live_update_status_with(&missing_sock, &snap, "/nonexistent/klpctl-bin") {
            LiveUpdateState::Ready(st) => {
                assert!(st.klp_enabled);
                assert_eq!(st.min_epoch, 3);
                assert_eq!(st.active_count, 0);
            }
            other => panic!("expected Ready from snapshot, got {other:?}"),
        }

        // Symlink snapshot fails closed (Degraded)
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&snap, &link).unwrap();
        assert!(matches!(
            probe_live_update_status_with(&missing_sock, &link, "/nonexistent/klpctl-bin"),
            LiveUpdateState::Degraded(_)
        ));

        // Oversized snapshot (> 16 KiB) fails closed
        let big = vec![b' '; MAX_LIVE_STATUS_BYTES + 1];
        fs::write(&snap, &big).unwrap();
        assert!(matches!(
            probe_live_update_status_with(&missing_sock, &snap, "/nonexistent/klpctl-bin"),
            LiveUpdateState::Degraded(_)
        ));

        // Live Unix socket takes precedence and enforces 16 KiB bound
        let sock_path = dir.join("liveupd.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let sock_json = br#"{"schema_version":1,"klp_enabled":true,"verifier_registered":true,"require_sig":true,"klp_active":true,"active_count":1,"min_epoch":9,"active_epoch":9,"transitions_ok":1,"transitions_timeout":0,"active_patches":[{"name":"kern-fix","target":"kernel","epoch":9,"key_id":"deadbeef","key_role":"boot"}],"hotswapped_kmods":[],"reloaded_services":[],"reboot_required":false,"reboot_reason":""}
"#;
        let handle = std::thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                let _ = conn.write_all(sock_json);
            }
        });
        match probe_live_update_status_with(&sock_path, &snap, "/nonexistent/klpctl-bin") {
            LiveUpdateState::Ready(st) => {
                assert!(st.klp_active);
                assert_eq!(st.active_patches[0].name, "kern-fix");
            }
            other => panic!("expected Ready from socket, got {other:?}"),
        }
        let _ = handle.join();

        // Fallback to klpctl binary (valid JSON, non-KLP exit -> Unavailable, oversized -> Degraded)
        use std::os::unix::fs::PermissionsExt;
        let fake_klpctl = dir.join("klpctl.sh");
        fs::write(
            &fake_klpctl,
            "#!/bin/sh\nprintf '{\"min_epoch\":4,\"active_epoch\":4,\"active_count\":1,\"transitions_ok\":2,\"transitions_timeout\":0,\"require_sig\":true,\"verifier_registered\":true,\"active_name\":\"kern-hotfix\"}\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_klpctl, fs::Permissions::from_mode(0o755)).unwrap();
        match probe_live_update_status_with(
            &missing_sock,
            &dir.join("missing.json"),
            fake_klpctl.to_str().unwrap(),
        ) {
            LiveUpdateState::Ready(st) => {
                assert!(st.klp_active);
                assert_eq!(st.active_patches[0].name, "kern-hotfix");
                assert_eq!(st.active_patches[0].key_role, "boot");
            }
            other => panic!("expected Ready from klpctl fallback, got {other:?}"),
        }

        let no_dev_klpctl = dir.join("klpctl-nodev.sh");
        fs::write(
            &no_dev_klpctl,
            "#!/bin/sh\necho 'klpctl: /dev/klp not found' >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&no_dev_klpctl, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            probe_live_update_status_with(
                &missing_sock,
                &dir.join("missing.json"),
                no_dev_klpctl.to_str().unwrap()
            ),
            LiveUpdateState::Unavailable
        );

        let big_klpctl = dir.join("klpctl-big.sh");
        fs::write(
            &big_klpctl,
            "#!/bin/sh\ndd if=/dev/zero bs=17000 count=1 2>/dev/null | tr '\\0' ' '\n",
        )
        .unwrap();
        fs::set_permissions(&big_klpctl, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            probe_live_update_status_with(
                &missing_sock,
                &dir.join("missing.json"),
                big_klpctl.to_str().unwrap()
            ),
            LiveUpdateState::Degraded(_)
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn boot_key_verification_fails_closed_on_mixed_roles_or_disabled_enforcement() {
        let verified = LiveUpdateStatus {
            schema_version: 1,
            klp_enabled: true,
            verifier_registered: true,
            require_sig: true,
            klp_active: true,
            active_count: 1,
            min_epoch: 5,
            active_epoch: 5,
            active_patches: vec![ActivePatchInfo {
                name: "kern-fix".into(),
                target: "kernel".into(),
                epoch: 5,
                key_id: "01234567".into(),
                key_role: "boot".into(),
            }],
            hotswapped_kmods: vec![HotswappedKmodInfo {
                name: "tessera_fs.ko".into(),
                epoch: 5,
                key_id: "89abcdef".into(),
                key_role: "boot".into(),
            }],
            ..Default::default()
        };
        assert!(is_boot_key_verified(&verified));

        // require_sig = false must fail closed even if items say key_role == "boot".
        let mut sig_off = verified.clone();
        sig_off.require_sig = false;
        assert!(!is_boot_key_verified(&sig_off));

        // verifier_registered = false must fail closed.
        let mut no_verifier = verified.clone();
        no_verifier.verifier_registered = false;
        assert!(!is_boot_key_verified(&no_verifier));

        // Mixed key_role across kmods or second active patch must fail closed.
        let mut mixed_kmod = verified.clone();
        mixed_kmod.hotswapped_kmods[0].key_role = "publisher".into();
        assert!(!is_boot_key_verified(&mixed_kmod));

        let mut mixed_patch = verified;
        mixed_patch.active_patches.push(ActivePatchInfo {
            name: "second-patch".into(),
            target: "kernel".into(),
            epoch: 6,
            key_id: "deadbeef".into(),
            key_role: String::new(),
        });
        assert!(!is_boot_key_verified(&mixed_patch));
    }

    #[test]
    fn parses_cas_delta_metrics_and_formats_savings() {
        let json = br#"{"schema_version":1,"klp_enabled":true,"verifier_registered":true,"require_sig":true,"klp_active":false,"active_count":0,"min_epoch":5,"reboot_required":true,"reboot_reason":"Staged 16.0-atrium-v2 in slot B","ab_active_slot":"A","ab_pending_slot":"B","ab_staged_release":"16.0-atrium-v2","cas_delta_target_bytes":10485760,"cas_delta_reused_bytes":9437184,"cas_delta_wire_bytes":1048576}"#;
        let parsed = parse_live_update_status_json(json).expect("valid CAS metrics JSON");
        assert_eq!(parsed.ab_staged_release.as_deref(), Some("16.0-atrium-v2"));
        assert_eq!(parsed.cas_delta_target_bytes, Some(10_485_760));
        assert_eq!(parsed.cas_delta_reused_bytes, Some(9_437_184));
        assert_eq!(parsed.cas_delta_wire_bytes, Some(1_048_576));

        let detail = format_cas_delta_detail(&parsed).expect("formatted CAS summary");
        assert!(detail.contains("Staged 16.0-atrium-v2 via CAS delta"));
        assert!(detail.contains("downloaded 1.0 MiB of 10.0 MiB (90% reused)"));

        // Overlong staged release (> 128 bytes) must fail closed.
        let long_rel = "x".repeat(MAX_STAGED_RELEASE_BYTES + 1);
        let bad_rel = format!(
            "{{\"schema_version\":1,\"klp_enabled\":true,\"verifier_registered\":true,\"require_sig\":true,\"active_count\":0,\"min_epoch\":5,\"reboot_required\":false,\"ab_staged_release\":\"{long_rel}\"}}"
        );
        assert!(parse_live_update_status_json(bad_rel.as_bytes()).is_err());

        // Non-uint cas_delta_wire_bytes must fail closed.
        let bad_num = br#"{"schema_version":1,"klp_enabled":true,"verifier_registered":true,"require_sig":true,"active_count":0,"min_epoch":5,"reboot_required":false,"cas_delta_wire_bytes":"100"}"#;
        assert!(parse_live_update_status_json(bad_num).is_err());

        let page = Page {
            available_os_update: Some(opifex::updates::OsUpdate {
                id: "16.0-atrium-v2".into(),
                release: "16.0-atrium-v2".into(),
                arch: "aarch64".into(),
                running_release: "16.0-atrium-v1".into(),
                has_cas_delta: true,
                bundle_archive_size: 4096,
                status: "available".into(),
            }),
            ..Default::default()
        };
        assert_eq!(
            page.effective_os_update().map(|u| u.release),
            Some("16.0-atrium-v2".into())
        );
    }
}
