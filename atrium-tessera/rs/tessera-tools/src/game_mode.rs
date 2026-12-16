//! Cooperative Game Mode background deferral via `moderamend-status.sock`
//! (`docs/spec/game-mode.md` §§3.3, 12.1).
//!
//! Queries `/var/run/atrium/moderamen-status/moderamend-status.sock`
//! (`MODERAMEN_STATUS_SOCK` override) with a `100 ms` timeout, a `16 KiB` frame
//! cap, and strict fail-open semantics: missing socket, `ECONNREFUSED`, `EOF`,
//! timeout, oversized frame, or malformed JSON are treated as Game Mode
//! inactive so maintenance tools never deadlock if `moderamend` is absent or
//! killed.

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const STATUS_SOCK: &str = "/var/run/atrium/moderamen-status/moderamend-status.sock";
pub const MAX_FRAME_BYTES: usize = 16 * 1024;
pub const IO_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_JSON_DEPTH: usize = 32;

pub fn status_sock_path() -> PathBuf {
    match std::env::var("MODERAMEN_STATUS_SOCK") {
        Ok(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => PathBuf::from(STATUS_SOCK),
    }
}

/// Strictly bounded recursive-descent JSON validator (zero external deps, zero
/// `unwrap`/`expect`) that validates the entire frame and extracts only the
/// top-level `"active": bool` field from a `moderamend-status.sock` snapshot.
struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.bytes.get(self.pos).copied()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_bytes(&mut self, lit: &[u8]) -> bool {
        let Some(end) = self.pos.checked_add(lit.len()) else {
            return false;
        };
        let Some(slice) = self.bytes.get(self.pos..end) else {
            return false;
        };
        if slice == lit {
            self.pos = end;
            true
        } else {
            false
        }
    }

    /// Consume a JSON string, returning `Some(raw_unescaped_eq)` only when the
    /// string is free of escapes and we check equality against `"active"`, while
    /// always validating full RFC 8259 string syntax.
    fn parse_string_is_active(&mut self) -> Option<bool> {
        if self.bump()? != b'"' {
            return None;
        }
        let start = self.pos;
        let mut has_escape = false;
        loop {
            let b = self.bump()?;
            match b {
                b'"' => {
                    let end = self.pos - 1;
                    if !has_escape {
                        return Some(self.bytes.get(start..end) == Some(b"active"));
                    }
                    return Some(false);
                }
                b'\\' => {
                    has_escape = true;
                    let esc = self.bump()?;
                    match esc {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            for _ in 0..4 {
                                let h = self.bump()?;
                                if !h.is_ascii_hexdigit() {
                                    return None;
                                }
                            }
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1F => return None,
                _ => {}
            }
        }
    }

    fn skip_number(&mut self) -> bool {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return false,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return false;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return false;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        true
    }

    fn skip_value(&mut self, depth: usize) -> Option<Option<bool>> {
        if depth > MAX_JSON_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'"' => {
                self.parse_string_is_active()?;
                Some(None)
            }
            b't' => {
                if self.expect_bytes(b"true") {
                    Some(Some(true))
                } else {
                    None
                }
            }
            b'f' => {
                if self.expect_bytes(b"false") {
                    Some(Some(false))
                } else {
                    None
                }
            }
            b'n' => {
                if self.expect_bytes(b"null") {
                    Some(None)
                } else {
                    None
                }
            }
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Some(None);
                }
                loop {
                    self.skip_ws();
                    self.parse_string_is_active()?;
                    self.skip_ws();
                    if self.bump()? != b':' {
                        return None;
                    }
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.bump()? {
                        b',' => continue,
                        b'}' => return Some(None),
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Some(None);
                }
                loop {
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.bump()? {
                        b',' => continue,
                        b']' => return Some(None),
                        _ => return None,
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                if self.skip_number() {
                    Some(None)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn parse_top_level_active(&mut self) -> Option<bool> {
        self.skip_ws();
        if self.bump()? != b'{' {
            return None;
        }
        self.skip_ws();
        let mut active: Option<bool> = None;
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.skip_ws();
            return if self.pos == self.bytes.len() {
                Some(false)
            } else {
                None
            };
        }
        loop {
            self.skip_ws();
            let is_active_key = self.parse_string_is_active()?;
            self.skip_ws();
            if self.bump()? != b':' {
                return None;
            }
            let val_bool = self.skip_value(1)?;
            if is_active_key {
                active = Some(val_bool?);
            }
            self.skip_ws();
            match self.bump()? {
                b',' => continue,
                b'}' => break,
                _ => return None,
            }
        }
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return None;
        }
        Some(active.unwrap_or(false))
    }
}

/// Parse a bounded UTF-8 JSON `StatusSnapshot` payload and return `true` only
/// when the JSON is valid and its top-level `"active"` boolean is `true`.
pub fn parse_status_active(payload: &[u8]) -> bool {
    if payload.is_empty() || payload.len() > MAX_FRAME_BYTES {
        return false;
    }
    if std::str::from_utf8(payload).is_err() {
        return false;
    }
    JsonCursor::new(payload).parse_top_level_active().unwrap_or(false)
}

/// Read one `[u32 LE len][UTF-8 JSON]` status snapshot from `sock`, failing
/// open (`false`) on missing socket, `ECONNREFUSED`, `EOF`, timeout, oversize
/// frame (`> 16 KiB`), or malformed JSON.
pub fn is_game_mode_active_at(sock: &Path) -> bool {
    let mut stream = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let mut hdr = [0u8; 4];
    if stream.read_exact(&mut hdr).is_err() {
        return false;
    }
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return false;
    }
    let mut body = vec![0u8; len];
    if stream.read_exact(&mut body).is_err() {
        return false;
    }
    parse_status_active(&body)
}

/// Query [`status_sock_path`] using [`is_game_mode_active_at`].
pub fn is_game_mode_active() -> bool {
    is_game_mode_active_at(&status_sock_path())
}

/// Return `true` only when `background` is set AND Game Mode is active at `sock`.
/// Interactive/default invocations (`background == false`) NEVER defer.
pub fn should_defer_background(background: bool, sock: &Path) -> bool {
    background && is_game_mode_active_at(sock)
}

/// Cooperative deferral gate for Tessera offline maintenance tools:
/// when `background` is `true` and [`status_sock_path`] reports active Game
/// Mode, prints a deferral notice and returns `true` so the caller can exit
/// cleanly before opening or mutating any pack/volume/image.
pub fn defer_if_background(tool_name: &str, background: bool) -> bool {
    if !background {
        return false;
    }
    if is_game_mode_active() {
        println!("{tool_name}: deferred while Game Mode is active");
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixListener;

    fn frame(body: &[u8]) -> Vec<u8> {
        let len = u32::try_from(body.len()).unwrap_or(u32::MAX);
        let mut out = len.to_le_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn parser_handles_valid_snapshots_and_rejects_spoofs_and_malformed() {
        assert!(parse_status_active(br#"{"active":true,"owner":"alice","game_jail":["app",1],"worker_jails":[]}"#));
        assert!(!parse_status_active(br#"{"active":false,"owner":null}"#));
        assert!(!parse_status_active(br#"{}"#));
        assert!(!parse_status_active(br#"{"note":"\"active\":true","active":false}"#));
        assert!(!parse_status_active(br#"{"nested":{"active":true},"active":false}"#));
        assert!(!parse_status_active(br#"{"nested":{"active":true}}"#));
        assert!(!parse_status_active(br#"{"active":"true"}"#));
        assert!(!parse_status_active(br#"{"active":1}"#));
        assert!(!parse_status_active(b"{not-valid-json"));
        assert!(!parse_status_active(br#"{"active":true"#));
        assert!(!parse_status_active(br#"{"active":true} extra"#));
        assert!(!parse_status_active(&[0xFF, 0xFE]));
        let too_big = format!("{{\"active\":true,\"pad\":\"{}\"}}", "a".repeat(MAX_FRAME_BYTES));
        assert!(!parse_status_active(too_big.as_bytes()));
    }

    #[test]
    fn socket_fails_open_on_missing_eof_timeout_oversize_and_malformed_and_honors_active() {
        let dir = std::path::PathBuf::from("/tmp").join(format!("tessera-gm-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Missing socket fails open.
        assert!(!is_game_mode_active_at(&dir.join("missing.sock")));
        assert!(!should_defer_background(true, &dir.join("missing.sock")));

        let sock = dir.join("status.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let handle = std::thread::spawn(move || {
            let responses = vec![
                // 1: active=true (for should_defer_background true)
                frame(br#"{"active":true,"owner":"alice","game_jail":["app-game",3]}"#),
                // 2: clean EOF
                Vec::new(),
                // 3: truncated body
                {
                    let mut v = 20u32.to_le_bytes().to_vec();
                    v.extend_from_slice(br#"{"active":true}"#);
                    v
                },
                // 4: oversized header (> MAX_FRAME_BYTES)
                ((MAX_FRAME_BYTES as u32) + 1).to_le_bytes().to_vec(),
                // 5: malformed JSON
                frame(b"{not-valid-json"),
                // 6: zero-length frame
                0u32.to_le_bytes().to_vec(),
                // 7: active=false
                frame(br#"{"active":false,"owner":null}"#),
                // 8: timeout (hold open longer than IO_TIMEOUT without sending)
                Vec::new(),
            ];
            for (idx, resp) in responses.into_iter().enumerate() {
                let (mut s, _) = listener.accept().unwrap();
                if idx == 7 {
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
                if !resp.is_empty() {
                    let _ = s.write_all(&resp);
                }
            }
        });

        // Interactive never even opens the socket.
        assert!(!should_defer_background(false, &sock));
        // 1: active=true -> defers when background=true
        assert!(should_defer_background(true, &sock));
        // 2: clean EOF -> fail-open
        assert!(!is_game_mode_active_at(&sock));
        // 3: truncated body -> fail-open
        assert!(!is_game_mode_active_at(&sock));
        // 4: oversized header -> fail-open
        assert!(!is_game_mode_active_at(&sock));
        // 5: malformed JSON -> fail-open
        assert!(!is_game_mode_active_at(&sock));
        // 6: zero-length frame -> fail-open
        assert!(!is_game_mode_active_at(&sock));
        // 7: active=false -> inactive
        assert!(!is_game_mode_active_at(&sock));
        // 8: read timeout -> fail-open
        assert!(!is_game_mode_active_at(&sock));

        handle.join().unwrap();
        // Listener is dropped while socket file remains -> ECONNREFUSED fails open.
        assert!(!is_game_mode_active_at(&sock));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
