//! Error types for the Atrium TPM 2.0 client.

use std::fmt;
use std::io;

/// Errors returned by [`crate::TpmClient`], transports, and wire parsers.
#[derive(Debug)]
pub enum TpmError {
    /// Underlying I/O error from `/dev/tpm0` or `swtpm` socket.
    Io(io::Error),
    /// Malformed, truncated, or oversized wire frame from the TPM or peer.
    Framing(&'static str),
    /// A declared length or item count exceeded its hard protocol bound.
    BoundedLimit(&'static str),
    /// Non-zero TPM 2.0 response code (`TPM_RC`).
    TpmRc(u32),
    /// Cryptographic validation failure (ECDH, HMAC, signature, or CFB).
    Crypto(&'static str),
    /// Session or command protocol invariant violated.
    Protocol(&'static str),
    /// Pinned primary key public point / Name did not match the enrolled key.
    PrimaryKeyMismatch,
    /// Invalid user argument or specification string.
    InvalidArg(&'static str),
}

impl TpmError {
    /// Returns the raw `TPM_RC` code if this error came from a TPM response.
    pub fn tpm_rc(&self) -> Option<u32> {
        match *self {
            TpmError::TpmRc(rc) => Some(rc),
            _ => None,
        }
    }

    /// Format a human-readable description of a TPM response code.
    pub fn format_rc(rc: u32) -> String {
        // TPM 2.0 Part 2 §6.6: format-1 errors have bit 7 (0x0080) set.
        if (rc & 0x0080) != 0 {
            let base = rc & 0x007F;
            let is_param = (rc & 0x0040) != 0;
            let idx = (rc >> 8) & 0x0F;
            let kind = if is_param {
                "P"
            } else if (rc & 0x0800) != 0 {
                "S"
            } else {
                "H"
            };
            format!("TPM_RC(0x{rc:08x}, {kind}{idx}+0x{base:02x})")
        } else {
            format!("TPM_RC(0x{rc:08x})")
        }
    }
}

impl fmt::Display for TpmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TpmError::Io(e) => write!(f, "TPM I/O error: {e}"),
            TpmError::Framing(msg) => write!(f, "TPM framing error: {msg}"),
            TpmError::BoundedLimit(msg) => write!(f, "TPM bounded limit exceeded: {msg}"),
            TpmError::TpmRc(rc) => write!(f, "TPM error: {}", Self::format_rc(*rc)),
            TpmError::Crypto(msg) => write!(f, "TPM crypto error: {msg}"),
            TpmError::Protocol(msg) => write!(f, "TPM protocol error: {msg}"),
            TpmError::PrimaryKeyMismatch => {
                write!(f, "TPM primary key mismatch (possible chip swap or MITM)")
            }
            TpmError::InvalidArg(msg) => write!(f, "invalid TPM argument: {msg}"),
        }
    }
}

impl std::error::Error for TpmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TpmError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for TpmError {
    fn from(err: io::Error) -> Self {
        TpmError::Io(err)
    }
}

pub type Result<T> = std::result::Result<T, TpmError>;
