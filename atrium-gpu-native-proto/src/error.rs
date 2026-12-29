//! Protocol, validation, shader manifest, and AOT archive error types.

use std::fmt;

/// Convenience result alias for `atrium-gpu-native-proto`.
pub type Result<T> = std::result::Result<T, ProtoError>;

/// Any framing, decoding, bounds, checksum, manifest, or state-machine error.
///
/// The executor treats any `ProtoError` from a peer as fatal to that session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoError {
    BadMagic([u8; 4]),
    UnsupportedVersion(u16),
    UnknownOpcode(u16),
    FrameTooLarge { len: u32, max: u32 },
    Truncated { needed: usize, remaining: usize },
    TrailingBytes(usize),
    InvalidTag { what: &'static str, value: u32 },
    CapExceeded { what: &'static str, got: u64, max: u64 },
    ArithmeticOverflow(&'static str),
    ShmOutOfBounds { offset: usize, len: usize, shm_len: usize },
    InvalidUtf8(&'static str),
    InvalidShader(&'static str),
    InvalidAot(&'static str),
    ChecksumMismatch(&'static str),
    ProtocolState(&'static str),
    InvalidResource(&'static str),
    Unsupported(&'static str),
    SessionPoisoned,
    Io(String),
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtoError::BadMagic(m) => write!(f, "bad magic: {:02x?}", m),
            ProtoError::UnsupportedVersion(v) => write!(f, "unsupported version: {v}"),
            ProtoError::UnknownOpcode(op) => write!(f, "unknown opcode: 0x{op:04x}"),
            ProtoError::FrameTooLarge { len, max } => {
                write!(f, "frame length {len} exceeds maximum {max}")
            }
            ProtoError::Truncated { needed, remaining } => {
                write!(f, "truncated input: needed {needed} bytes, {remaining} remaining")
            }
            ProtoError::TrailingBytes(n) => write!(f, "unexpected {n} trailing bytes"),
            ProtoError::InvalidTag { what, value } => {
                write!(f, "invalid {what} tag: {value}")
            }
            ProtoError::CapExceeded { what, got, max } => {
                write!(f, "{what} exceeds cap: got {got}, max {max}")
            }
            ProtoError::ArithmeticOverflow(what) => write!(f, "arithmetic overflow: {what}"),
            ProtoError::ShmOutOfBounds { offset, len, shm_len } => write!(
                f,
                "shared memory range {offset}..+{len} out of bounds for {shm_len} bytes"
            ),
            ProtoError::InvalidUtf8(what) => write!(f, "invalid UTF-8 in {what}"),
            ProtoError::InvalidShader(msg) => write!(f, "invalid shader: {msg}"),
            ProtoError::InvalidAot(msg) => write!(f, "invalid AOT archive: {msg}"),
            ProtoError::ChecksumMismatch(what) => write!(f, "checksum mismatch: {what}"),
            ProtoError::ProtocolState(msg) => write!(f, "protocol state error: {msg}"),
            ProtoError::InvalidResource(msg) => write!(f, "invalid resource: {msg}"),
            ProtoError::Unsupported(msg) => write!(f, "unsupported operation: {msg}"),
            ProtoError::SessionPoisoned => {
                write!(f, "session is poisoned after a prior protocol error")
            }
            ProtoError::Io(msg) => write!(f, "I/O error: {msg}"),
        }
    }
}

impl std::error::Error for ProtoError {}

impl From<std::io::Error> for ProtoError {
    fn from(e: std::io::Error) -> Self {
        ProtoError::Io(e.to_string())
    }
}
