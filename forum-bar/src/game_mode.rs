//! Bounded fail-open reader for `moderamend-status.sock` and Game Mode toggle
//! helper for `forum-bar` (`docs/spec/game-mode.md` §§2.1, 8.3, 10).
//!
//! Frame format: `[u32 LE len][UTF-8 JSON]` (`<= MAX_STATUS_FRAME_BYTES = 16 KiB`).
//! Any unreachable socket, timeout, `EOF`, oversized frame, or malformed JSON
//! fails open to `GameModeShown::default()` (`available: false, active: false`).

use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use forum_ctl::{decode, encode, read_frame, write_frame, GameModeCommand, Intent, Reply};

/// Canonical read-only Game Mode status socket served by `moderamend`.
pub const DEFAULT_STATUS_SOCK: &str = "/var/run/atrium/moderamen-status/moderamend-status.sock";

/// Hard frame cap matching `moderamen::proto::MAX_FRAME_BYTES` (`16 KiB`).
pub const MAX_STATUS_FRAME_BYTES: usize = 16 * 1024;

const MAX_JSON_DEPTH: usize = 8;
const MAX_JSON_STR_BYTES: usize = 4096;
const QUERY_TIMEOUT: Duration = Duration::from_millis(80);
const RECONNECT_BACKOFF: Duration = Duration::from_secs(1);

/// Resolve `moderamend-status.sock` (`$MODERAMEN_STATUS_SOCK` if non-empty, else default).
pub fn status_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("MODERAMEN_STATUS_SOCK") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(DEFAULT_STATUS_SOCK)
}

/// Sanitized Game Mode status rendered by `BarView`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GameModeShown {
    pub available: bool,
    pub active: bool,
    pub owner: Option<String>,
    pub jail_name: Option<String>,
}

/// Bounded `[u32 LE len][payload]` reader: rejects `0` and `> max_bytes` before allocation.
pub fn read_status_frame_bounded<R: Read>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut hdr = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        let Some(dst) = hdr.get_mut(read..) else {
            return Err(io::Error::new(ErrorKind::InvalidData, "header slice"));
        };
        match reader.read(dst) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "truncated status frame header",
                ));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_le_bytes(hdr) as usize;
    let cap = max_bytes.min(MAX_STATUS_FRAME_BYTES);
    if len == 0 || len > cap {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("status frame length {len} outside 1..={cap}"),
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), &'static str> {
        self.skip_ws();
        match self.bytes.get(self.pos) {
            Some(&b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            _ => Err("unexpected token"),
        }
    }

    fn take_literal(&mut self, lit: &[u8]) -> Result<(), &'static str> {
        self.skip_ws();
        let end = self.pos.checked_add(lit.len()).ok_or("overflow")?;
        let slice = self.bytes.get(self.pos..end).ok_or("truncated literal")?;
        if slice == lit {
            self.pos = end;
            Ok(())
        } else {
            Err("invalid literal")
        }
    }

    fn parse_bool(&mut self) -> Result<bool, &'static str> {
        match self.peek() {
            Some(b't') => {
                self.take_literal(b"true")?;
                Ok(true)
            }
            Some(b'f') => {
                self.take_literal(b"false")?;
                Ok(false)
            }
            _ => Err("expected boolean"),
        }
    }

    fn parse_string(&mut self) -> Result<String, &'static str> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos).ok_or("unterminated escape")?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let end = self.pos.checked_add(4).ok_or("overflow")?;
                            let hex = self.bytes.get(self.pos..end).ok_or("short \\u escape")?;
                            let s = std::str::from_utf8(hex).map_err(|_| "bad utf8")?;
                            let cp = u32::from_str_radix(s, 16).map_err(|_| "bad hex")?;
                            let ch = char::from_u32(cp).ok_or("invalid unicode")?;
                            out.push(ch);
                            self.pos = end;
                        }
                        _ => return Err("bad escape"),
                    }
                }
                0..=0x1f => return Err("control character in string"),
                _ => {
                    let start = self.pos - 1;
                    let rest = self.bytes.get(start..).ok_or("eof")?;
                    let valid = match std::str::from_utf8(rest) {
                        Ok(s) => s,
                        Err(e) => std::str::from_utf8(
                            rest.get(..e.valid_up_to()).ok_or("bad utf8")?,
                        )
                        .map_err(|_| "bad utf8")?,
                    };
                    let ch = valid.chars().next().ok_or("bad utf8")?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
            if out.len() > MAX_JSON_STR_BYTES {
                return Err("string exceeds limit");
            }
        }
        Err("unterminated string")
    }

    fn skip_number(&mut self) -> Result<(), &'static str> {
        self.skip_ws();
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        let mut digits = 0usize;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                self.pos += 1;
                digits += 1;
            } else {
                break;
            }
        }
        if digits == 0 {
            return Err("invalid number");
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            let mut frac = 0usize;
            while let Some(&b) = self.bytes.get(self.pos) {
                if b.is_ascii_digit() {
                    self.pos += 1;
                    frac += 1;
                } else {
                    break;
                }
            }
            if frac == 0 {
                return Err("invalid number fraction");
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let mut exp = 0usize;
            while let Some(&b) = self.bytes.get(self.pos) {
                if b.is_ascii_digit() {
                    self.pos += 1;
                    exp += 1;
                } else {
                    break;
                }
            }
            if exp == 0 {
                return Err("invalid number exponent");
            }
        }
        if self.pos == start {
            return Err("empty number");
        }
        Ok(())
    }

    fn parse_u64(&mut self) -> Result<u64, &'static str> {
        self.skip_ws();
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err("expected unsigned integer");
        }
        let s = std::str::from_utf8(self.bytes.get(start..self.pos).ok_or("bad range")?)
            .map_err(|_| "bad utf8")?;
        s.parse::<u64>().map_err(|_| "u64 overflow")
    }

    fn parse_posture_mode(&mut self) -> Result<crate::power::PowerPosture, &'static str> {
        self.expect_byte(b'{')?;
        let mut mode = String::new();
        let mut level: Option<u64> = None;
        if self.peek() != Some(b'}') {
            loop {
                let k = self.parse_string()?;
                self.expect_byte(b':')?;
                match k.as_str() {
                    "mode" => mode = self.parse_string()?,
                    "level" => level = Some(self.parse_u64()?),
                    _ => self.skip_value(0)?,
                }
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => {
                        self.pos += 1;
                        break;
                    }
                    _ => return Err("expected , or } in posture_mode"),
                }
            }
        } else {
            self.pos += 1;
        }
        Ok(crate::power::PowerPosture::from_wire(&mode, level))
    }

    fn parse_power_object(&mut self) -> Result<crate::power::PowerShown, &'static str> {
        self.expect_byte(b'{')?;
        let mut out = crate::power::PowerShown {
            available: true,
            ..crate::power::PowerShown::default()
        };
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(out);
        }
        loop {
            let key = self.parse_string()?;
            self.expect_byte(b':')?;
            match key.as_str() {
                "posture_mode" => out.posture = self.parse_posture_mode()?,
                "baseline_posture" => out.baseline_posture = self.parse_u64()?.min(10) as u8,
                "stage" => out.stage = sanitize_token(&self.parse_string()?),
                "on_ac" => out.on_ac = self.parse_bool()?,
                "battery_percent" => {
                    if self.peek() == Some(b'n') {
                        self.take_literal(b"null")?;
                        out.battery_percent = None;
                    } else {
                        out.battery_percent = Some(self.parse_u64()?.min(100) as u8);
                    }
                }
                "battery_charging" => out.battery_charging = self.parse_bool()?,
                "lid_open" => out.lid_open = self.parse_bool()?,
                "thermal_critical" => out.thermal_critical = self.parse_bool()?,
                "blank_inhibited" => out.blank_inhibited = self.parse_bool()?,
                "sleep_inhibited" => out.sleep_inhibited = self.parse_bool()?,
                "active_inhibitors" => out.active_inhibitors = self.parse_u64()? as usize,
                _ => self.skip_value(0)?,
            }
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err("expected , or } in power object"),
            }
        }
        Ok(out)
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), &'static str> {
        if depth > MAX_JSON_DEPTH {
            return Err("json nesting too deep");
        }
        match self.peek() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b't') => self.take_literal(b"true"),
            Some(b'f') => self.take_literal(b"false"),
            Some(b'n') => self.take_literal(b"null"),
            Some(b'{') => {
                self.expect_byte(b'{')?;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    let _ = self.parse_string()?;
                    self.expect_byte(b':')?;
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("expected , or }"),
                    }
                }
            }
            Some(b'[') => {
                self.expect_byte(b'[')?;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("expected , or ]"),
                    }
                }
            }
            Some(b'-' | b'0'..=b'9') => self.skip_number(),
            _ => Err("unexpected json value"),
        }
    }

    fn parse_jail_name(&mut self) -> Result<Option<String>, &'static str> {
        match self.peek() {
            Some(b'n') => {
                self.take_literal(b"null")?;
                Ok(None)
            }
            Some(b'[') => {
                // `moderamen::proto::StatusSnapshot` serializes `game_jail: Option<(String, u64)>`
                // as `["app-...", gen]`.
                self.expect_byte(b'[')?;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(None);
                }
                let raw = self.parse_string()?;
                let s = sanitize_token(&raw);
                let name = (!s.is_empty()).then_some(s);
                while self.peek() == Some(b',') {
                    self.pos += 1;
                    self.skip_value(2)?;
                }
                self.expect_byte(b']')?;
                Ok(name)
            }
            Some(b'{') => {
                self.expect_byte(b'{')?;
                let mut name = None;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(None);
                }
                loop {
                    let key = self.parse_string()?;
                    self.expect_byte(b':')?;
                    if key == "name" {
                        let s = sanitize_token(&self.parse_string()?);
                        if !s.is_empty() {
                            name = Some(s);
                        }
                    } else {
                        self.skip_value(2)?;
                    }
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(name);
                        }
                        _ => return Err("expected , or }"),
                    }
                }
            }
            _ => Err("expected null, array, or object for game_jail"),
        }
    }
}

fn sanitize_token(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect()
}

/// Strictly parse one `moderamend::proto::StatusSnapshot` JSON payload for Game Mode.
#[allow(dead_code)]
pub fn parse_status_json(bytes: &[u8]) -> Result<GameModeShown, &'static str> {
    parse_status_and_power_json(bytes).map(|(gm, _)| gm)
}

/// Strictly parse one `moderamend::proto::StatusSnapshot` JSON payload (Game Mode + Power).
pub fn parse_status_and_power_json(
    bytes: &[u8],
) -> Result<(GameModeShown, crate::power::PowerShown), &'static str> {
    if bytes.len() > MAX_STATUS_FRAME_BYTES {
        return Err("oversized status json");
    }
    let _ = std::str::from_utf8(bytes).map_err(|_| "invalid utf-8")?;
    let mut cur = JsonCursor::new(bytes);
    cur.expect_byte(b'{')?;
    let mut active: Option<bool> = None;
    let mut owner: Option<String> = None;
    let mut jail_name: Option<String> = None;
    let mut power = crate::power::PowerShown::default();
    if cur.peek() != Some(b'}') {
        loop {
            let key = cur.parse_string()?;
            cur.expect_byte(b':')?;
            match key.as_str() {
                "active" => {
                    if active.is_some() {
                        return Err("duplicate active");
                    }
                    active = Some(cur.parse_bool()?);
                }
                "owner" => {
                    if cur.peek() == Some(b'n') {
                        cur.take_literal(b"null")?;
                        owner = None;
                    } else {
                        let clean = sanitize_token(&cur.parse_string()?);
                        owner = (!clean.is_empty()).then_some(clean);
                    }
                }
                "game_jail" => {
                    jail_name = cur.parse_jail_name()?;
                }
                "power" => {
                    if cur.peek() == Some(b'n') {
                        cur.take_literal(b"null")?;
                    } else {
                        power = cur.parse_power_object()?;
                    }
                }
                _ => cur.skip_value(1)?,
            }
            match cur.peek() {
                Some(b',') => cur.pos += 1,
                Some(b'}') => break,
                _ => return Err("expected , or }"),
            }
        }
    }
    cur.expect_byte(b'}')?;
    cur.skip_ws();
    if cur.pos != bytes.len() {
        return Err("trailing json bytes");
    }
    Ok((
        GameModeShown {
            available: true,
            active: active.ok_or("missing active field")?,
            owner,
            jail_name,
        },
        power,
    ))
}

/// Read one bounded status snapshot frame from a connected stream (fail-open).
#[cfg_attr(not(test), allow(dead_code))]
pub fn read_status_from_stream<R: Read>(reader: &mut R) -> GameModeShown {
    read_status_and_power_from_stream(reader).0
}

/// Read one bounded Game Mode + Power status snapshot frame (fail-open).
pub fn read_status_and_power_from_stream<R: Read>(
    reader: &mut R,
) -> (GameModeShown, crate::power::PowerShown) {
    let Ok(Some(bytes)) = read_status_frame_bounded(reader, MAX_STATUS_FRAME_BYTES) else {
        return (GameModeShown::default(), crate::power::PowerShown::default());
    };
    parse_status_and_power_json(&bytes).unwrap_or_default()
}

/// Fail-open single-shot query to `sock` (`EOF` / `ECONNREFUSED` / timeout / bad data -> inactive).
#[cfg_attr(not(test), allow(dead_code))]
pub fn query_status_at(sock: &Path, timeout: Duration) -> GameModeShown {
    query_status_and_power_at(sock, timeout).0
}

/// Fail-open single-shot query returning Game Mode + Power state.
pub fn query_status_and_power_at(
    sock: &Path,
    timeout: Duration,
) -> (GameModeShown, crate::power::PowerShown) {
    let Ok(mut stream) = UnixStream::connect(sock) else {
        return (GameModeShown::default(), crate::power::PowerShown::default());
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    read_status_and_power_from_stream(&mut stream)
}

/// Fail-open single-shot query using `status_socket_path()`.
#[allow(dead_code)]
pub fn query_status_fail_open() -> GameModeShown {
    query_status_at(&status_socket_path(), QUERY_TIMEOUT)
}

/// Fail-open single-shot Game Mode + Power query using `status_socket_path()`.
pub fn query_status_and_power_fail_open() -> (GameModeShown, crate::power::PowerShown) {
    query_status_and_power_at(&status_socket_path(), QUERY_TIMEOUT)
}

/// Background non-blocking subscriber for `moderamend-status.sock`.
///
/// Emits `GameModeShown` on connect and on each pushed snapshot, falling back to
/// `GameModeShown::default()` on disconnect/EOF so `BarView` never blocks.
#[allow(dead_code)]
pub fn follow() -> Receiver<GameModeShown> {
    follow_with_waker(None)
}

/// Like [`follow`], waking `waker` whenever Game Mode status transitions.
#[allow(dead_code)]
pub fn follow_with_waker(waker: Option<pergola::window::Waker>) -> Receiver<GameModeShown> {
    let (tx, rx) = mpsc::channel();
    let combined = follow_status_and_power_with_waker(waker);
    let _ = std::thread::Builder::new()
        .name("forum-bar-gm-map".into())
        .spawn(move || {
            while let Ok((gm, _)) = combined.recv() {
                if tx.send(gm).is_err() {
                    break;
                }
            }
        });
    rx
}

/// Subscribe to both Game Mode and Power snapshots on a single `moderamend-status.sock` connection.
pub fn follow_status_and_power_with_waker(
    waker: Option<pergola::window::Waker>,
) -> Receiver<(GameModeShown, crate::power::PowerShown)> {
    follow_at(status_socket_path(), waker)
}

fn follow_at(
    path: PathBuf,
    waker: Option<pergola::window::Waker>,
) -> Receiver<(GameModeShown, crate::power::PowerShown)> {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("forum-bar-gm".into())
        .spawn(move || {
            let mut last_sent = (GameModeShown::default(), crate::power::PowerShown::default());
            loop {
                match UnixStream::connect(&path) {
                    Ok(mut stream) => {
                        let _ = stream.set_read_timeout(None);
                        let _ = stream.set_write_timeout(Some(QUERY_TIMEOUT));
                        loop {
                            match read_status_frame_bounded(&mut stream, MAX_STATUS_FRAME_BYTES) {
                                Ok(Some(bytes)) => {
                                    let parsed =
                                        parse_status_and_power_json(&bytes).unwrap_or_default();
                                    let stop = !parsed.0.available;
                                    if parsed != last_sent {
                                        last_sent = parsed.clone();
                                        if tx.send(parsed).is_err() {
                                            return;
                                        }
                                        if let Some(w) = &waker {
                                            w.wake();
                                        }
                                    }
                                    if stop {
                                        break;
                                    }
                                }
                                Ok(None) | Err(_) => break,
                            }
                        }
                    }
                    Err(_) => {}
                }
                let fallback = (GameModeShown::default(), crate::power::PowerShown::default());
                if last_sent != fallback {
                    last_sent = fallback.clone();
                    if tx.send(fallback).is_err() {
                        return;
                    }
                    if let Some(w) = &waker {
                        w.wake();
                    }
                }
                std::thread::sleep(RECONNECT_BACKOFF);
            }
        });
    rx
}

/// Send `Intent::GameMode { action: GameModeCommand::Toggle }` over a connected stream.
pub fn toggle_over_stream<S: Read + Write>(stream: &mut S) -> Result<(bool, bool), String> {
    let req = encode(&Intent::GameMode {
        action: GameModeCommand::Toggle,
    })
    .map_err(|e| format!("encode Intent::GameMode: {e}"))?;
    write_frame(stream, &req).map_err(|e| format!("write forum-ctl frame: {e}"))?;
    let rep_bytes = read_frame(stream).map_err(|e| format!("read forum-ctl reply: {e}"))?;
    match decode::<Reply>(&rep_bytes).map_err(|e| format!("decode forum-ctl reply: {e}"))? {
        Reply::GameMode { active, manual, .. } => Ok((active, manual)),
        Reply::Err { message } => Err(message),
        other => Err(format!("unexpected forum-ctl reply: {other:?}")),
    }
}

/// Send `Intent::GameMode { action: GameModeCommand::Toggle }` via `forum-ctl` socket.
pub fn toggle_via_sock(sock: &Path) -> Result<(bool, bool), String> {
    let mut stream =
        UnixStream::connect(sock).map_err(|e| format!("connect {}: {e}", sock.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    toggle_over_stream(&mut stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn parses_active_and_inactive_status_snapshots_including_extra_fields() {
        let active_tuple_json = br#"{"active":true,"owner":"alice","game_jail":["app-game",3],"worker_jails":[["w0",1]],"profile":"interactive_realtime"}"#;
        assert_eq!(
            parse_status_json(active_tuple_json),
            Ok(GameModeShown {
                available: true,
                active: true,
                owner: Some("alice".into()),
                jail_name: Some("app-game".into()),
            })
        );

        let active_obj_json = br#"{"active":true,"owner":"alice","game_jail":{"name":"app-game","gen":3},"worker_jails":[{"name":"w0","gen":1}],"profile":"interactive_realtime"}"#;
        assert_eq!(
            parse_status_json(active_obj_json),
            Ok(GameModeShown {
                available: true,
                active: true,
                owner: Some("alice".into()),
                jail_name: Some("app-game".into()),
            })
        );

        let inactive_json = br#"{"active":false,"owner":null,"game_jail":null}"#;
        assert_eq!(
            parse_status_json(inactive_json),
            Ok(GameModeShown {
                available: true,
                active: false,
                owner: None,
                jail_name: None,
            })
        );
    }

    #[test]
    fn missing_malformed_eof_and_oversized_frames_fail_open() {
        // Missing socket path fails open without blocking.
        let missing = PathBuf::from("/nonexistent/atrium-test/moderamend-status.sock");
        assert_eq!(
            query_status_at(&missing, Duration::from_millis(20)),
            GameModeShown::default()
        );

        // Clean EOF returns default inactive.
        let (srv, mut cli) = UnixStream::pair().unwrap();
        drop(srv);
        assert_eq!(read_status_from_stream(&mut cli), GameModeShown::default());

        // Malformed JSON fails open.
        let (mut srv, mut cli) = UnixStream::pair().unwrap();
        srv.write_all(&frame(b"{not valid json")).unwrap();
        assert_eq!(read_status_from_stream(&mut cli), GameModeShown::default());

        // Oversized (> 16 KiB) declared length rejected before reading payload.
        let (mut srv, mut cli) = UnixStream::pair().unwrap();
        srv.write_all(&((MAX_STATUS_FRAME_BYTES as u32) + 1).to_le_bytes())
            .unwrap();
        drop(srv);
        assert_eq!(read_status_from_stream(&mut cli), GameModeShown::default());

        // Missing required `"active"` field fails open.
        assert!(parse_status_json(br#"{"owner":"alice"}"#).is_err());
    }

    #[test]
    fn toggle_sends_forum_ctl_game_mode_toggle_intent() {
        let (mut srv, mut cli) = UnixStream::pair().unwrap();
        let h = std::thread::spawn(move || {
            let req_bytes = read_frame(&mut srv).unwrap();
            let intent: Intent = decode(&req_bytes).unwrap();
            assert_eq!(
                intent,
                Intent::GameMode {
                    action: GameModeCommand::Toggle
                }
            );
            let rep = encode(&Reply::GameMode {
                active: true,
                manual: true,
                surface_id: 17,
                output_id: 1,
            })
            .unwrap();
            write_frame(&mut srv, &rep).unwrap();
        });

        assert_eq!(toggle_over_stream(&mut cli), Ok((true, true)));
        h.join().unwrap();
    }

    #[test]
    fn parses_status_snapshot_with_power_telemetry() {
        let json = br#"{"active":false,"owner":null,"game_jail":null,"power":{"posture_mode":{"mode":"manual","level":2},"baseline_posture":2,"stage":"dimmed","on_ac":false,"battery_percent":64,"battery_charging":false,"lid_open":true,"external_displays":0,"thermal_critical":false,"blank_inhibited":false,"sleep_inhibited":true,"active_inhibitors":1,"timeouts":{"ac_dim_secs":300,"ac_lock_secs":600,"ac_lock_display_off_secs":30,"ac_suspend_secs":0,"bat_dim_secs":120,"bat_lock_secs":180,"bat_lock_display_off_secs":15,"bat_suspend_secs":600,"dim_backlight_percent":20,"normal_backlight_percent":80,"low_battery_threshold":20}}}"#;
        let (gm, pwr) = parse_status_and_power_json(json).unwrap();
        assert!(!gm.active);
        assert!(pwr.available);
        assert_eq!(pwr.posture, crate::power::PowerPosture::LowPower);
        assert_eq!(pwr.baseline_posture, 2);
        assert_eq!(pwr.stage, "dimmed");
        assert!(!pwr.on_ac);
        assert_eq!(pwr.battery_percent, Some(64));
        assert!(!pwr.battery_charging);
        assert!(pwr.sleep_inhibited);
        assert_eq!(pwr.active_inhibitors, 1);

        let desktop_json = br#"{"active":true,"owner":"bob","game_jail":["g",1],"power":{"posture_mode":{"mode":"auto"},"baseline_posture":5,"stage":"active","on_ac":true,"battery_percent":null,"battery_charging":false,"lid_open":true,"thermal_critical":false,"blank_inhibited":false,"sleep_inhibited":false,"active_inhibitors":0}}"#;
        let (gm2, pwr2) = parse_status_and_power_json(desktop_json).unwrap();
        assert!(gm2.active);
        assert_eq!(pwr2.posture, crate::power::PowerPosture::Auto);
        assert!(pwr2.on_ac);
        assert_eq!(pwr2.battery_percent, None);
    }
}
