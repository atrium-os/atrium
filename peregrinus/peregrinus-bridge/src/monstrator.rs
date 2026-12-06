//! Monstrator URL validator and link-opening client (`http:` / `https:` only).

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::BridgeError;

/// Canonical Monstrator socket inside a Portcullis jail.
pub const JAILED_MONSTRATOR_SOCKET: &str = "/atrium/sockets/monstrator/monstrator.sock";
/// Environment override for Monstrator's socket.
pub const MONSTRATOR_SOCKET_ENV: &str = "MONSTRATOR_SOCKET";
/// Maximum URL byte length accepted by Peregrinus (bounded well below Monstrator's 16 KiB line cap).
pub const MAX_URL_LEN: usize = 8192;
/// Maximum Monstrator reply line bytes.
pub const MAX_REPLY_LINE: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum AskWire {
    OpenLink {
        url: String,
        activation: [u8; 16],
        choose: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum AnswerWire {
    Opened,
    NotOpened { why: String },
}

/// Resolve the Monstrator socket path (`$MONSTRATOR_SOCKET` or `/atrium/sockets/monstrator/monstrator.sock`).
pub fn default_socket_path() -> PathBuf {
    std::env::var_os(MONSTRATOR_SOCKET_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(JAILED_MONSTRATOR_SOCKET))
}

/// Strictly validate a guest-provided URL before forwarding to Monstrator.
///
/// Only `http://` and `https://` URLs with a non-empty authority/host, bounded length,
/// and zero control characters or ASCII whitespace are permitted.
pub fn validate_http_url(url: &str) -> Result<&str, BridgeError> {
    if url.is_empty() {
        return Err(BridgeError::InvalidUrl("empty URL"));
    }
    if url.len() > MAX_URL_LEN {
        return Err(BridgeError::InvalidUrl("URL exceeds MAX_URL_LEN"));
    }
    if url.chars().any(|c| c.is_control() || c.is_ascii_whitespace()) {
        return Err(BridgeError::InvalidUrl("control character or whitespace in URL"));
    }

    let rest = if let Some(prefix) = url.get(..7) {
        if prefix.eq_ignore_ascii_case("http://") {
            url.get(7..).unwrap_or("")
        } else if let Some(https_prefix) = url.get(..8) {
            if https_prefix.eq_ignore_ascii_case("https://") {
                url.get(8..).unwrap_or("")
            } else {
                return Err(BridgeError::InvalidUrl("only http: and https: schemes are allowed"));
            }
        } else {
            return Err(BridgeError::InvalidUrl("only http: and https: schemes are allowed"));
        }
    } else {
        return Err(BridgeError::InvalidUrl("only http: and https: schemes are allowed"));
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return Err(BridgeError::InvalidUrl("URL missing valid host authority"));
    }
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((v6_host, tail)) = after_open.split_once(']') else {
            return Err(BridgeError::InvalidUrl("unclosed IPv6 host literal"));
        };
        if v6_host.is_empty() {
            return Err(BridgeError::InvalidUrl("empty IPv6 host"));
        }
        if !tail.is_empty() {
            let Some(port) = tail.strip_prefix(':') else {
                return Err(BridgeError::InvalidUrl("invalid host:port authority"));
            };
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err(BridgeError::InvalidUrl("invalid port in authority"));
            }
        }
        v6_host
    } else if let Some((h, port)) = authority.split_once(':') {
        if h.is_empty() || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(BridgeError::InvalidUrl("invalid host:port authority"));
        }
        h
    } else {
        authority
    };
    if host.is_empty() {
        return Err(BridgeError::InvalidUrl("empty host in URL"));
    }
    Ok(url)
}

/// Send a validated `http:`/`https:` URL and gesture `activation` token to Monstrator.
pub fn open_url(
    sock: &Path,
    url: &str,
    activation: [u8; 16],
    timeout: Duration,
) -> Result<Result<(), String>, BridgeError> {
    let checked = validate_http_url(url)?;
    if activation == [0u8; 16] {
        return Err(BridgeError::InvalidUrl("missing non-zero activation token"));
    }
    let stream = UnixStream::connect(sock)?;
    open_url_on_stream(stream, checked, activation, timeout)
}

/// Same as [`open_url`], operating on an already-connected stream (useful for tests).
pub fn open_url_on_stream(
    mut stream: UnixStream,
    url: &str,
    activation: [u8; 16],
    timeout: Duration,
) -> Result<Result<(), String>, BridgeError> {
    let checked = validate_http_url(url)?;
    if activation == [0u8; 16] {
        return Err(BridgeError::InvalidUrl("missing non-zero activation token"));
    }
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut line = serde_json::to_vec(&AskWire::OpenLink {
        url: checked.to_owned(),
        activation,
        choose: false,
    })
    .map_err(|e| BridgeError::Execution(format!("serialize monstrator Ask: {e}")))?;
    line.push(b'\n');
    stream.write_all(&line)?;

    let mut limited = BufReader::new(stream.take((MAX_REPLY_LINE + 1) as u64));
    let mut reply_line = String::new();
    limited.read_line(&mut reply_line)?;
    if reply_line.len() > MAX_REPLY_LINE {
        return Err(BridgeError::Invalid("monstrator reply exceeded MAX_REPLY_LINE"));
    }
    let ans: AnswerWire = serde_json::from_str(reply_line.trim_end())
        .map_err(|_| BridgeError::Invalid("malformed monstrator reply"))?;
    match ans {
        AnswerWire::Opened => Ok(Ok(())),
        AnswerWire::NotOpened { why } => Ok(Err(why)),
    }
}
