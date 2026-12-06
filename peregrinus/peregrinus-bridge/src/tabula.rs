//! Tabula clipboard client (`CLASS_CLIPBOARD = 2` via `aqueduct`), strictly gated by
//! `peregrinus_input::ActivationLedger`.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aqueduct::{classes::CLASS_CLIPBOARD, flag, Connection as AqConn, Hash};
use serde::{Deserialize, Serialize};

use crate::error::BridgeError;

/// Canonical in-jail Tabula socket path.
pub const JAILED_TABULA_SOCKET: &str = "/atrium/sockets/clipboard/clipboard.sock";
/// Environment override for Tabula's socket path.
pub const TABULA_SOCKET_ENV: &str = "TABULA_SOCKET";
/// Maximum clipboard UTF-8 bytes accepted from Tabula.
pub const MAX_CLIPBOARD_BYTES: usize = peregrinus_wire::MAX_CLIPBOARD_BYTES;

mod op {
    pub const SET: u16 = 0x01;
    pub const GET: u16 = 0x03;
    pub const EV_CHANGED: u16 = 0x80;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FormatWire {
    mime: String,
    hash: Hash,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SetWire {
    token: [u8; 16],
    formats: Vec<FormatWire>,
    sensitive: bool,
    for_uid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GetWire {
    token: [u8; 16],
    accept: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum ReplyWire {
    Ok,
    Dragging { drag_id: u64 },
    Offers { formats: Vec<String>, generation: u64 },
    Got { format: FormatWire },
    Empty,
    Refused { reason: u8, detail: u8 },
}

/// Resolve the Tabula socket path (`$TABULA_SOCKET` or `/atrium/sockets/clipboard/clipboard.sock`).
pub fn default_socket_path() -> PathBuf {
    std::env::var_os(TABULA_SOCKET_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(JAILED_TABULA_SOCKET))
}

/// Client for Tabula (`CLASS_CLIPBOARD = 2`).
pub struct TabulaClient {
    conn: AqConn,
}

impl TabulaClient {
    pub fn connect(path: &Path) -> Result<Self, BridgeError> {
        let mut conn = AqConn::connect(path)?;
        conn.set_cache_cap(4 * 1024 * 1024);
        Ok(Self { conn })
    }

    pub fn wrap(stream: UnixStream) -> Result<Self, BridgeError> {
        let mut conn = AqConn::wrap(stream)?;
        conn.set_cache_cap(4 * 1024 * 1024);
        Ok(Self { conn })
    }

    fn call<T: Serialize>(&mut self, opcode: u16, req: &T) -> Result<ReplyWire, BridgeError> {
        let payload = postcard::to_stdvec(req)
            .map_err(|e| BridgeError::Execution(format!("encode tabula request: {e}")))?;
        self.conn
            .send_message(CLASS_CLIPBOARD, opcode, flag::RESPONSE_EXPECTED, &payload)?;
        self.conn.set_read_timeout(Some(Duration::from_secs(2)))?;
        loop {
            let msg = self.conn.recv_message()?;
            if msg.opcode_class == CLASS_CLIPBOARD && msg.op == op::EV_CHANGED {
                continue;
            }
            if msg.opcode_class != CLASS_CLIPBOARD
                || msg.op != opcode
                || (msg.flags & flag::IS_RESPONSE) == 0
            {
                return Err(BridgeError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected Tabula response envelope",
                )));
            }
            return postcard::from_bytes(&msg.payload)
                .map_err(|_| BridgeError::Invalid("malformed Tabula reply"));
        }
    }

    /// Upload UTF-8 text to Tabula using an activation token verified by `ActivationLedger`.
    pub fn set_utf8(&mut self, token: [u8; 16], text: &str) -> Result<(), BridgeError> {
        if token == [0u8; 16] {
            return Err(BridgeError::ClipboardDenied("zero activation token"));
        }
        if text.len() > MAX_CLIPBOARD_BYTES || text.contains('\0') {
            return Err(BridgeError::ClipboardDenied("clipboard text invalid or oversized"));
        }
        let hash = self.conn.upload_blob(text.as_bytes())?;
        let req = SetWire {
            token,
            formats: vec![FormatWire {
                mime: "text/plain".to_owned(),
                hash,
            }],
            sensitive: false,
            for_uid: None,
        };
        match self.call(op::SET, &req)? {
            ReplyWire::Ok => Ok(()),
            ReplyWire::Refused { .. } => Err(BridgeError::ClipboardDenied("Tabula refused SET")),
            _ => Err(BridgeError::Invalid("unexpected Tabula SET reply")),
        }
    }

    /// Fetch UTF-8 text from Tabula using an activation token verified by `ActivationLedger`.
    pub fn get_utf8(&mut self, token: [u8; 16]) -> Result<Option<String>, BridgeError> {
        if token == [0u8; 16] {
            return Err(BridgeError::ClipboardDenied("zero activation token"));
        }
        let req = GetWire {
            token,
            accept: vec!["text/plain".to_owned()],
        };
        match self.call(op::GET, &req)? {
            ReplyWire::Got { format } => {
                let Some(bytes) = self.conn.cache_get(&format.hash) else {
                    return Err(BridgeError::Invalid("Tabula reply missing CAS payload"));
                };
                if bytes.len() > MAX_CLIPBOARD_BYTES {
                    return Err(BridgeError::ClipboardDenied("received clipboard exceeds limit"));
                }
                let text = String::from_utf8(bytes)
                    .map_err(|_| BridgeError::ClipboardDenied("clipboard payload not UTF-8"))?;
                if text.contains('\0') {
                    return Err(BridgeError::ClipboardDenied("NUL in clipboard payload"));
                }
                Ok(Some(text))
            }
            ReplyWire::Empty => Ok(None),
            ReplyWire::Refused { .. } => Err(BridgeError::ClipboardDenied("Tabula refused GET")),
            _ => Err(BridgeError::Invalid("unexpected Tabula GET reply")),
        }
    }
}
