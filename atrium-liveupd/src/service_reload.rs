//! Zero-drop daemon reload client driving `portcullisd`'s supervisor socket
//! (`/var/run/atrium/portcullisd-supervisor.sock`).

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::sig::{validate_ident_token, SigVerifyError, MAX_TOKEN_LEN};

pub const DEFAULT_SUPERVISOR_SOCKET_PATH: &str = "/var/run/atrium/portcullisd-supervisor.sock";
pub const SUPERVISOR_PROTO_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 16_384;
pub const SERVICE_RELOAD_MIN_TIMEOUT_MS: u32 = 500;
pub const SERVICE_RELOAD_MAX_TIMEOUT_MS: u32 = 30_000;
pub const SERVICE_RELOAD_DEFAULT_TIMEOUT_MS: u32 = 5_000;

#[derive(Debug, Error)]
pub enum ServiceReloadError {
    #[error("I/O error communicating with supervisor socket: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid service reload parameter: {0}")]
    InvalidInput(String),
    #[error("protocol framing or JSON error: {0}")]
    Protocol(String),
    #[error("protocol version mismatch (server={0}, client={SUPERVISOR_PROTO_VERSION})")]
    ProtoMismatch(u32),
    #[error("portcullisd rejected reload: {0}")]
    SupervisorRejected(String),
}

impl From<SigVerifyError> for ServiceReloadError {
    fn from(e: SigVerifyError) -> Self {
        Self::InvalidInput(e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SupervisorRequest {
    Hello { version: u32 },
    Ping,
    ReloadService { name: String, timeout_ms: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SupervisorResponse {
    Hello {
        version: u32,
    },
    Pong,
    ServiceReloaded {
        name: String,
        rolled_back: bool,
        #[serde(default)]
        pid: Option<i32>,
        #[serde(default)]
        reason: Option<String>,
    },
    Ok,
    Error {
        message: String,
    },
    ProtoMismatch {
        server_version: u32,
    },
    UnknownOp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceReloadOutcome {
    pub name: String,
    pub rolled_back: bool,
    pub pid: Option<i32>,
    pub reason: Option<String>,
}

/// Validate service token and strict `500..=30_000` timeout range.
pub fn validate_reload_params(name: &str, timeout_ms: u32) -> Result<(), ServiceReloadError> {
    validate_ident_token(name, MAX_TOKEN_LEN)?;
    if !(SERVICE_RELOAD_MIN_TIMEOUT_MS..=SERVICE_RELOAD_MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(ServiceReloadError::InvalidInput(format!(
            "timeout_ms {timeout_ms} out of allowed range {SERVICE_RELOAD_MIN_TIMEOUT_MS}..={SERVICE_RELOAD_MAX_TIMEOUT_MS}"
        )));
    }
    Ok(())
}

fn write_json_line(stream: &mut UnixStream, req: &SupervisorRequest) -> Result<(), ServiceReloadError> {
    let mut line = serde_json::to_string(req)
        .map_err(|e| ServiceReloadError::Protocol(format!("encode request: {e}")))?;
    line.push('\n');
    if line.len() > MAX_FRAME_BYTES {
        return Err(ServiceReloadError::Protocol(
            "outgoing frame exceeds MAX_FRAME_BYTES".into(),
        ));
    }
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn read_json_line_bounded(stream: &mut UnixStream) -> Result<SupervisorResponse, ServiceReloadError> {
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte)?;
        if n == 0 {
            if buf.is_empty() {
                return Err(ServiceReloadError::Protocol(
                    "unexpected EOF reading supervisor response".into(),
                ));
            }
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        if buf.len() >= MAX_FRAME_BYTES {
            return Err(ServiceReloadError::Protocol(format!(
                "supervisor response exceeds {MAX_FRAME_BYTES} bytes"
            )));
        }
        buf.push(byte[0]);
    }
    serde_json::from_slice(&buf)
        .map_err(|e| ServiceReloadError::Protocol(format!("decode supervisor response: {e}")))
}

/// Send `ReloadService { name, timeout_ms }` to `portcullisd`'s supervisor
/// socket at `socket_path` (default `/var/run/atrium/portcullisd-supervisor.sock`).
pub fn reload_service_via_socket(
    socket_path: &Path,
    name: &str,
    timeout_ms: u32,
) -> Result<ServiceReloadOutcome, ServiceReloadError> {
    validate_reload_params(name, timeout_ms)?;

    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;

    write_json_line(
        &mut stream,
        &SupervisorRequest::Hello {
            version: SUPERVISOR_PROTO_VERSION,
        },
    )?;
    match read_json_line_bounded(&mut stream)? {
        SupervisorResponse::Hello { version } if version == SUPERVISOR_PROTO_VERSION => {}
        SupervisorResponse::Hello { version } => {
            return Err(ServiceReloadError::ProtoMismatch(version));
        }
        SupervisorResponse::ProtoMismatch { server_version } => {
            return Err(ServiceReloadError::ProtoMismatch(server_version));
        }
        SupervisorResponse::Error { message } => {
            return Err(ServiceReloadError::SupervisorRejected(message));
        }
        other => {
            return Err(ServiceReloadError::Protocol(format!(
                "unexpected handshake response: {other:?}"
            )));
        }
    }

    let wait_ms = (timeout_ms as u64).saturating_add(5_000);
    stream.set_read_timeout(Some(Duration::from_millis(wait_ms)))?;

    write_json_line(
        &mut stream,
        &SupervisorRequest::ReloadService {
            name: name.to_owned(),
            timeout_ms,
        },
    )?;

    match read_json_line_bounded(&mut stream)? {
        SupervisorResponse::ServiceReloaded {
            name: resp_name,
            rolled_back,
            pid,
            reason,
        } => {
            if resp_name != name {
                return Err(ServiceReloadError::Protocol(format!(
                    "mismatched service name in response: expected '{name}', got '{resp_name}'"
                )));
            }
            Ok(ServiceReloadOutcome {
                name: resp_name,
                rolled_back,
                pid,
                reason,
            })
        }
        SupervisorResponse::Ok => Ok(ServiceReloadOutcome {
            name: name.to_owned(),
            rolled_back: false,
            pid: None,
            reason: None,
        }),
        SupervisorResponse::Error { message } => {
            Err(ServiceReloadError::SupervisorRejected(message))
        }
        SupervisorResponse::UnknownOp => Err(ServiceReloadError::SupervisorRejected(
            "supervisor does not support reload_service".into(),
        )),
        other => Err(ServiceReloadError::Protocol(format!(
            "unexpected reload response: {other:?}"
        ))),
    }
}
