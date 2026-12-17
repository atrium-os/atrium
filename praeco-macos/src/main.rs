//! `praeco-macos` — notifications daemon.
//!
//! Listens on a unix socket for CLASS_NOTIFY POST
//! requests, mints a notification id, appends a record
//! to a log file. v0 doesn't route to the native macOS
//! Notification Center; the wire shape matches what
//! the production Praeco would consume.
//!
//! # Wire
//!
//! Op 0 = POST_NOTIFICATION
//!   payload:
//!     u8  urgency  (0=low, 1=normal, 2=high)
//!     u16 title_len LE
//!     <title_bytes UTF-8>
//!     u16 body_len LE
//!     <body_bytes UTF-8>
//!   response:
//!     u8  status (0=OK, !=0 error)
//!     u64 notification_id LE (zero on error)

use aqueduct::classes::CLASS_NOTIFY;
use aqueduct::envelope::{self, flag, Header};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{atomic::{AtomicU64, Ordering}, Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const OP_POST_NOTIFICATION: u16 = 0;

const POST_STATUS_OK: u8 = 0;
const POST_STATUS_MALFORMED: u8 = 1;

fn main() -> ExitCode {
    if std::env::args().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let socket_path = resolve_socket_path();
    let log_path = resolve_log_path();

    let _ = std::fs::remove_file(&socket_path);
    if let Some(parent) = socket_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let log_file = match OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!(
                "praeco-macos: cannot open log file {}: {}",
                log_path.display(),
                e
            );
            return ExitCode::FAILURE;
        }
    };

    let listener = match UnixListener::bind(&socket_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("praeco-macos: bind {}: {}", socket_path.display(), e);
            return ExitCode::FAILURE;
        }
    };

    eprintln!(
        "praeco-macos: listening on {} -> {}",
        socket_path.display(),
        log_path.display()
    );

    let next_id = Arc::new(AtomicU64::new(1));
    let log = Arc::new(Mutex::new(log_file));

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        let next_id = next_id.clone();
        let log = log.clone();
        thread::spawn(move || handle_client(stream, next_id, log));
    }
    ExitCode::SUCCESS
}

fn handle_client(
    mut stream: UnixStream,
    next_id: Arc<AtomicU64>,
    log: Arc<Mutex<File>>,
) {
    loop {
        let req = match read_envelope(&mut stream) {
            Ok(r) => r,
            Err(_) => return,
        };
        if req.opcode_class != CLASS_NOTIFY || req.op != OP_POST_NOTIFICATION {
            continue;
        }

        // Decode urgency + title + body.
        let (urgency_str, title, body) = match decode_post(&req.payload) {
            Some(v) => v,
            None => {
                let _ = write_response(&mut stream, POST_STATUS_MALFORMED, 0);
                continue;
            }
        };

        let id = next_id.fetch_add(1, Ordering::SeqCst);

        let line = format!(
            "{}\tid={}\turgency={}\ttitle={:?}\tbody={:?}\n",
            timestamp_iso8601(),
            id,
            urgency_str,
            title,
            body,
        );
        {
            let mut f = log.lock().unwrap();
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
        }

        // Optionally deliver to the macOS Notification
        // Center via osascript. Off by default —
        // existing tests + headless usage rely on the
        // log-only path.
        if std::env::var_os("INSULA_PRAECOD_BACKEND")
            .as_deref().map(|v| v == "osascript") == Some(true)
        {
            deliver_osascript(&title, &body);
        }

        if write_response(&mut stream, POST_STATUS_OK, id).is_err() {
            return;
        }
    }
}

/// Surface a notification through macOS's
/// NotificationCenter using `osascript`. Per-process
/// override env var: `INSULA_PRAECOD_OSASCRIPT_BIN`
/// lets tests point at a stub.
///
/// osascript escapes: inside an `"..."` literal, AppleScript
/// uses `\"` for embedded quotes and `\\` for backslashes;
/// it does not interpret other backslash escapes (so a
/// stray `\n` in the body shows up literally). For v0 we
/// just sanitize: replace `"` with `'` and drop control
/// chars, then wrap.
fn deliver_osascript(title: &str, body: &str) {
    let bin = std::env::var("INSULA_PRAECOD_OSASCRIPT_BIN")
        .unwrap_or_else(|_| "/usr/bin/osascript".to_string());
    let safe_title = sanitize_for_osa(title);
    let safe_body = sanitize_for_osa(body);
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        safe_body, safe_title,
    );
    let _ = std::process::Command::new(bin)
        .arg("-e").arg(&script)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

fn sanitize_for_osa(s: &str) -> String {
    s.chars().filter_map(|c| match c {
        '"' => Some('\''),
        '\\' => Some('/'),
        c if c.is_control() => None,
        c => Some(c),
    }).collect()
}

fn decode_post(payload: &[u8]) -> Option<(&'static str, String, String)> {
    if payload.is_empty() {
        return None;
    }
    let urgency = payload[0];
    let urgency_str = match urgency {
        0 => "low",
        1 => "normal",
        2 => "high",
        _ => "?",
    };
    let rest = &payload[1..];
    let (title_bytes, rest) = read_lp_string(rest)?;
    let (body_bytes, _rest) = read_lp_string(rest)?;
    let title = std::str::from_utf8(title_bytes).ok()?.to_string();
    let body = std::str::from_utf8(body_bytes).ok()?.to_string();
    Some((urgency_str, title, body))
}

const MAX_ENVELOPE_PAYLOAD: usize = 64 * 1024;

fn validate_envelope_len(len: u32) -> Result<usize, &'static str> {
    let n = len as usize;
    if n > MAX_ENVELOPE_PAYLOAD {
        return Err("envelope payload exceeds 64 KiB cap");
    }
    Ok(n)
}

fn read_lp_string(buf: &[u8]) -> Option<(&[u8], &[u8])> {
    if buf.len() < 2 {
        return None;
    }
    let len = u16::from_le_bytes([buf[0], buf[1]]) as usize;
    let end = 2usize.checked_add(len)?;
    let s = buf.get(2..end)?;
    Some((s, &buf[end..]))
}

fn read_envelope(s: &mut UnixStream) -> std::io::Result<aqueduct::Message> {
    use std::io::Read;
    let mut hdr = [0u8; envelope::HEADER_LEN];
    s.read_exact(&mut hdr)?;
    let header = Header::decode(&hdr)?;
    let payload_len = validate_envelope_len(header.length)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut payload = vec![0u8; payload_len];
    s.read_exact(&mut payload)?;
    Ok(aqueduct::Message {
        opcode_class: header.opcode_class,
        op: header.op,
        flags: header.flags,
        kind: if (header.flags & flag::IS_RESPONSE) != 0 {
            aqueduct::MessageKind::Response
        } else {
            aqueduct::MessageKind::Request
        },
        payload,
    })
}

fn write_response(
    stream: &mut UnixStream,
    status: u8,
    id: u64,
) -> std::io::Result<()> {
    let mut payload = Vec::with_capacity(9);
    payload.push(status);
    payload.extend_from_slice(&id.to_le_bytes());

    let header = Header::new(
        CLASS_NOTIFY,
        OP_POST_NOTIFICATION,
        flag::IS_RESPONSE,
        payload.len() as u32,
    );
    stream.write_all(&header.encode())?;
    stream.write_all(&payload)?;
    stream.flush()
}

fn timestamp_iso8601() -> String {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let ms = d.subsec_millis();
    let days = secs / 86_400;
    let s_of_day = secs % 86_400;
    let h = s_of_day / 3600;
    let m = (s_of_day / 60) % 60;
    let s = s_of_day % 60;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year, month, day, h, m, s, ms
    )
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let clamped = days.clamp(-3_652_425, 3_652_425);
    let z = clamped + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let yy = if m <= 2 { y + 1 } else { y };
    (yy as i32, m as u32, d as u32)
}

fn resolve_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("INSULA_PRAECOD_SOCKET") {
        return PathBuf::from(p);
    }
    let base = std::env::var("XDG_RUNTIME_DIR")
        .or_else(|_| std::env::var("TMPDIR"))
        .unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(base).join("praeco-macos.sock")
}

fn resolve_log_path() -> PathBuf {
    if let Ok(p) = std::env::var("INSULA_PRAECOD_LOG_FILE") {
        return PathBuf::from(p);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join("Library").join("Logs").join("praeco.log");
    }
    PathBuf::from("/tmp/praeco.log")
}

fn print_usage() {
    eprintln!(
        "Usage: praeco-macos [--help]

Listens on a unix socket for CLASS_NOTIFY POST_NOTIFICATION
requests and appends each notification to a log file.

Environment:
  INSULA_PRAECOD_SOCKET     listen path
  INSULA_PRAECOD_LOG_FILE   output log file
  INSULA_PRAECOD_BACKEND    'file' (default) or 'osascript' (delivers
                            to macOS NotificationCenter via osascript)
  INSULA_PRAECOD_OSASCRIPT_BIN override path to osascript (tests)"
    );
}

#[cfg(test)]
mod w24_tests {
    use super::*;

    #[test]
    fn read_lp_string_bounds_length_safely() {
        assert_eq!(read_lp_string(&[]), None);
        assert_eq!(read_lp_string(&[1]), None);
        assert_eq!(read_lp_string(&[5, 0, b'a', b'b']), None);
        assert_eq!(
            read_lp_string(&[2, 0, b'h', b'i', b'!']),
            Some((&b"hi"[..], &b"!"[..]))
        );
    }

    #[test]
    fn validate_envelope_len_enforces_cap() {
        assert_eq!(validate_envelope_len(0), Ok(0));
        assert_eq!(
            validate_envelope_len(MAX_ENVELOPE_PAYLOAD as u32),
            Ok(MAX_ENVELOPE_PAYLOAD)
        );
        assert!(validate_envelope_len((MAX_ENVELOPE_PAYLOAD as u32) + 1).is_err());
        assert!(validate_envelope_len(u32::MAX).is_err());
    }

    #[test]
    fn civil_from_days_handles_epoch_and_extremes() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        let (_, m_min, d_min) = civil_from_days(i64::MIN);
        assert!((1..=12).contains(&m_min) && (1..=31).contains(&d_min));
        let (_, m_max, d_max) = civil_from_days(i64::MAX);
        assert!((1..=12).contains(&m_max) && (1..=31).contains(&d_max));
    }

    #[test]
    fn sanitize_for_osa_strips_control_and_escapes_quotes() {
        assert_eq!(sanitize_for_osa("a\"b\\c\n\x00d"), "a'b/cd");
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(18)]
    fn praeco_read_lp_string_never_panics() {
        let buf: [u8; 16] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        if let Some((s, rest)) = read_lp_string(&buf[..len]) {
            assert!(2 + s.len() + rest.len() == len);
        }
    }

    #[kani::proof]
    fn praeco_validate_envelope_len_bounded() {
        let len: u32 = kani::any();
        if let Ok(n) = validate_envelope_len(len) {
            assert!(n <= MAX_ENVELOPE_PAYLOAD);
            assert!(n == len as usize);
        } else {
            assert!((len as usize) > MAX_ENVELOPE_PAYLOAD);
        }
    }

    #[kani::proof]
    fn praeco_civil_from_days_valid_month_day() {
        let days: i64 = kani::any();
        let (_y, m, d) = civil_from_days(days);
        assert!((1..=12).contains(&m));
        assert!((1..=31).contains(&d));
    }
}
