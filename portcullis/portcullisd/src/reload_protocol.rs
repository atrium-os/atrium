//! Wire protocol and host client for zero-drop live reload of supervised
//! system services (`atrium-portcullisd-bootstrap`).
//!
//! Newline-delimited JSON over `/var/run/atrium/portcullisd-supervisor.sock`,
//! strictly bounded to `MAX_FRAME_BYTES` (16 KiB) per frame and authenticated
//! via `getpeereid(2)` (root or explicitly authorized `atrium-liveupd` uid).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Default admin control socket served by `atrium-portcullisd-bootstrap`.
pub const SUPERVISOR_SOCKET_PATH: &str = "/var/run/atrium/portcullisd-supervisor.sock";

/// Wire protocol version.
pub const PROTO_VERSION: u32 = 1;

/// Maximum inbound/outbound JSON frame length in bytes (16 KiB).
pub const MAX_FRAME_BYTES: usize = 16 * 1024;

/// Minimum allowed `timeout_ms` for `ReloadService`.
pub const MIN_TIMEOUT_MS: u64 = 500;

/// Maximum allowed `timeout_ms` for `ReloadService`.
pub const MAX_TIMEOUT_MS: u64 = 30_000;

/// Default `timeout_ms` when omitted by a caller.
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;

/// Maximum service name length in bytes.
pub const MAX_SERVICE_NAME_LEN: usize = 64;

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Hello { version: u32 },
    Ping,
    ReloadService {
        name: String,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Hello { version: u32 },
    Pong,
    ServiceReloaded {
        name: String,
        rolled_back: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    ProtoMismatch { server_version: u32 },
    Error { message: String },
}

/// Outcome returned by the host library `reload_service` client API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadOutcome {
    pub name: String,
    pub rolled_back: bool,
    pub pid: Option<i32>,
    pub reason: Option<String>,
}

/// Zero-allocation byte validator matching [`validate_service_name`].
pub(crate) fn valid_service_name_bytes(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_SERVICE_NAME_LEN {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    let mut prev_dot = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if !(b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
            return false;
        }
        if b == b'.' && prev_dot {
            return false;
        }
        prev_dot = b == b'.';
        i += 1;
    }
    true
}

/// Zero-allocation bound check for [`validate_timeout_ms`].
pub(crate) fn valid_timeout_ms(timeout_ms: u64) -> bool {
    (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&timeout_ms)
}

/// Validate a supervised service name: strict token `[a-zA-Z0-9._-]`,
/// 1..=64 bytes, starting with ASCII alphanumeric, and free of `".."`.
pub fn validate_service_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_SERVICE_NAME_LEN {
        return Err(format!(
            "service name length {} out of bounds (1..={MAX_SERVICE_NAME_LEN})",
            name.len()
        ));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(format!(
            "service name {name:?} must start with an ASCII letter or digit"
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "service name {name:?} contains invalid characters (allowed: [a-zA-Z0-9._-])"
        ));
    }
    if !valid_service_name_bytes(bytes) {
        return Err(format!("service name {name:?} must not contain \"..\""));
    }
    Ok(())
}

/// Validate `timeout_ms` within `MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS`.
pub fn validate_timeout_ms(timeout_ms: u64) -> Result<Duration, String> {
    if !valid_timeout_ms(timeout_ms) {
        return Err(format!(
            "timeout_ms {timeout_ms} out of bounds ({MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS})"
        ));
    }
    Ok(Duration::from_millis(timeout_ms))
}

/// Read one newline-delimited JSON frame bounded by `MAX_FRAME_BYTES`.
fn read_bounded_line<R: BufRead>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let n = r
        .take((MAX_FRAME_BYTES as u64) + 1)
        .read_until(b'\n', &mut line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "peer closed connection",
        ));
    }
    if line.last() != Some(&b'\n') {
        let msg = if line.len() > MAX_FRAME_BYTES {
            "frame exceeds MAX_FRAME_BYTES"
        } else {
            "frame truncated before newline"
        };
        return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
    }
    Ok(line)
}

pub fn read_request<R: BufRead>(r: &mut R) -> io::Result<Request> {
    let line = read_bounded_line(r)?;
    serde_json::from_slice(line.trim_ascii_end())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad request: {e}")))
}

pub fn read_response<R: BufRead>(r: &mut R) -> io::Result<Response> {
    let line = read_bounded_line(r)?;
    serde_json::from_slice(line.trim_ascii_end())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad response: {e}")))
}

pub fn write_request<W: Write>(w: &mut W, req: &Request) -> io::Result<()> {
    write_frame(w, req)
}

pub fn write_response<W: Write>(w: &mut W, resp: &Response) -> io::Result<()> {
    write_frame(w, resp)
}

fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(msg).map_err(io::Error::other)?;
    if line.len() >= MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "outbound frame exceeds MAX_FRAME_BYTES",
        ));
    }
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()
}

fn connect_and_hello(
    socket_path: &Path,
    read_timeout: Duration,
) -> io::Result<(BufReader<UnixStream>, UnixStream)> {
    let stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(read_timeout))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    write_request(&mut writer, &Request::Hello {
        version: PROTO_VERSION,
    })?;
    match read_response(&mut reader)? {
        Response::Hello { version } if version == PROTO_VERSION => Ok((reader, writer)),
        Response::ProtoMismatch { server_version } => Err(io::Error::other(format!(
            "supervisor speaks protocol v{server_version}, client speaks v{PROTO_VERSION}"
        ))),
        Response::Error { message } => Err(io::Error::new(io::ErrorKind::PermissionDenied, message)),
        other => Err(io::Error::other(format!("unexpected hello reply: {other:?}"))),
    }
}

/// Request a zero-drop live reload of `name` over `socket_path`.
pub fn reload_service(
    socket_path: &Path,
    name: &str,
    timeout_ms: u64,
) -> io::Result<ReloadOutcome> {
    validate_service_name(name)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let timeout = validate_timeout_ms(timeout_ms)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // Allow reload + bounded rollback grace on the socket read timeout.
    let read_budget = timeout.saturating_mul(2).saturating_add(Duration::from_secs(5));
    let (mut reader, mut writer) = connect_and_hello(socket_path, read_budget)?;
    write_request(&mut writer, &Request::ReloadService {
        name: name.to_string(),
        timeout_ms,
    })?;
    match read_response(&mut reader)? {
        Response::ServiceReloaded {
            name,
            rolled_back,
            pid,
            reason,
        } => Ok(ReloadOutcome {
            name,
            rolled_back,
            pid,
            reason,
        }),
        Response::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!(
            "unexpected reload reply: {other:?}"
        ))),
    }
}

/// Ping the supervisor control socket.
pub fn ping(socket_path: &Path) -> io::Result<()> {
    let (mut reader, mut writer) = connect_and_hello(socket_path, Duration::from_secs(5))?;
    write_request(&mut writer, &Request::Ping)?;
    match read_response(&mut reader)? {
        Response::Pong => Ok(()),
        Response::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!("unexpected ping reply: {other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_service_names_strictly() {
        assert!(validate_service_name("atrium-frescod").is_ok());
        assert!(validate_service_name("atrium_lyrad.v2").is_ok());
        assert!(validate_service_name("0svc").is_ok());

        for bad in [
            "",
            ".",
            "..",
            "../etc/passwd",
            "a/../b",
            "a..b",
            "-leading-dash",
            ".leading-dot",
            "_leading_under",
            "foo/bar",
            "foo bar",
            "foo\0bar",
            &"a".repeat(MAX_SERVICE_NAME_LEN + 1),
        ] {
            assert!(validate_service_name(bad).is_err(), "{bad:?} should fail");
        }
    }

    #[test]
    fn validates_timeout_bounds() {
        assert!(validate_timeout_ms(MIN_TIMEOUT_MS).is_ok());
        assert!(validate_timeout_ms(DEFAULT_TIMEOUT_MS).is_ok());
        assert!(validate_timeout_ms(MAX_TIMEOUT_MS).is_ok());
        assert!(validate_timeout_ms(0).is_err());
        assert!(validate_timeout_ms(MIN_TIMEOUT_MS - 1).is_err());
        assert!(validate_timeout_ms(MAX_TIMEOUT_MS + 1).is_err());
        assert!(validate_timeout_ms(u64::MAX).is_err());
    }

    #[test]
    fn round_trip_and_bounded_frames() {
        let mut buf = Vec::new();
        write_request(&mut buf, &Request::ReloadService {
            name: "atrium-lyrad".into(),
            timeout_ms: 5000,
        })
        .unwrap();
        let mut r = BufReader::new(&buf[..]);
        assert_eq!(
            read_request(&mut r).unwrap(),
            Request::ReloadService {
                name: "atrium-lyrad".into(),
                timeout_ms: 5000,
            }
        );

        let huge = vec![b'a'; MAX_FRAME_BYTES + 16];
        let mut hr = BufReader::new(&huge[..]);
        let err = read_request(&mut hr).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
