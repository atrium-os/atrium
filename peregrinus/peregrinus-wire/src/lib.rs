//! `peregrinus-wire` — FEN1 Fenestra wire protocol framing, codec, and strict validation.
//!
//! Matches the Vaahana Fenestra wire format (`len: u32 LE | tag: u8 | body`,
//! `len = 1 + body.len()`, `MAX_RECORD_BYTES = 16 MiB`). Every untrusted byte
//! buffer is bounds-checked and dimension-checked with checked arithmetic before
//! allocating.

pub mod frame;
pub mod input;
pub mod scene;

use std::io::{self, Read, Write};

pub use frame::{
    read_record, try_read_record, write_record, Record, RecordDecoder, WindowHeader,
    WINDOW_HEADER_LEN, WINDOW_MAGIC,
};
pub use input::{Ack, InputEvent, PadState, ACK_LEN, MAX_PADS};
pub use scene::{
    clipboard_record_decode, clipboard_record_encode, cursor_hint, op, pointer_lock_decode,
    pointer_lock_encode, rumble_decode, rumble_encode, Cursor, FrameBegin, GuestSgSeg, MeshTri,
    OpRecord, PixelFormat, SceneOp, ShmSurfaceDesc,
};

/// Maximum record length (`1 + body.len()`): 16 MiB.
pub const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

/// Maximum surface width or height in pixels.
pub const MAX_SURFACE_DIM: u32 = 8192;

/// Maximum surface row stride in bytes (`MAX_SURFACE_DIM * 4`).
pub const MAX_STRIDE: u32 = MAX_SURFACE_DIM * 4;

/// Maximum surface backing store size (64 MiB).
pub const MAX_SURFACE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum scatter-gather segments per `SHM_SURFACE` record.
pub const MAX_SG_SEGMENTS: usize = 16_384;

/// Maximum triangles per `NODE_SET_MESH` scene op.
pub const MAX_MESH_TRIANGLES: usize = 16_384;

/// Maximum UTF-8 clipboard payload bytes (1 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;

/// Maximum cursor image dimension per side (256 px).
pub const MAX_CURSOR_SIDE: u16 = 256;

/// `BEGIN.features` flag: retained 2D/3D triangle mesh nodes.
pub const FEATURE_MESH_VIEW: u32 = 1 << 0;
/// `BEGIN.features` flag: local-VM single-pass `ShmSurface` slot extension.
pub const FEATURE_SHM_SURFACE: u32 = 1 << 1;

/// FEN1 record tags (`len: u32 LE | tag: u8 | body`).
pub mod tag {
    pub const BEGIN: u8 = 1;
    pub const OP: u8 = 2;
    pub const BLOB: u8 = 3;
    pub const END: u8 = 4;
    pub const BLOB_LZ4: u8 = 5;
    pub const OPS_LZ4: u8 = 6;
    pub const SHM_SURFACE: u8 = 7;
    pub const WINDOW_CLOSE: u8 = 8;
    pub const CLIPBOARD: u8 = 9;
    pub const CURSOR: u8 = 10;
    pub const POINTER_LOCK: u8 = 11;
    pub const RUMBLE: u8 = 12;

    pub const ACK: u8 = 0x81;
    pub const INPUT: u8 = 0x82;
    pub const HOST_CLIPBOARD: u8 = 0x83;
}

/// Errors returned by FEN1 framing, decoding, encoding, or validation.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("record length {0} out of bounds (1..={MAX_RECORD_BYTES})")]
    RecordLength(usize),
    #[error("truncated payload: expected {expected} bytes, got {actual}")]
    Truncated { expected: usize, actual: usize },
    #[error("unexpected payload length {actual}, expected {expected}")]
    LengthMismatch { expected: usize, actual: usize },
    #[error("integer overflow while validating {0}")]
    Overflow(&'static str),
    #[error("invalid FEN1 window magic {0:#x}")]
    InvalidMagic(u32),
    #[error("unknown or unsupported record tag {0:#x}")]
    UnknownTag(u8),
    #[error("invalid field value: {0}")]
    InvalidField(&'static str),
    #[error("invalid UTF-8 in clipboard payload")]
    InvalidUtf8,
}

/// Decoded guest-to-host FEN1 message.
#[derive(Debug, Clone, PartialEq)]
pub enum GuestMessage {
    Begin(FrameBegin),
    Op(OpRecord),
    Blob(Vec<u8>),
    End { version: u64 },
    ShmSurface(ShmSurfaceDesc),
    WindowClose { window: u32 },
    Clipboard { window: u32, text: String },
    Cursor(Cursor),
    PointerLock { window: u32, on: bool },
    Rumble { pad: u8, low: u16, high: u16 },
}

impl GuestMessage {
    pub fn decode_record(rec: Record) -> Result<Self, WireError> {
        match rec.tag {
            tag::BEGIN => Ok(Self::Begin(FrameBegin::decode(&rec.body)?)),
            tag::OP => Ok(Self::Op(OpRecord::decode(&rec.body)?)),
            tag::BLOB => Ok(Self::Blob(rec.body)),
            tag::END => {
                if rec.body.len() != 8 {
                    return Err(WireError::LengthMismatch {
                        expected: 8,
                        actual: rec.body.len(),
                    });
                }
                Ok(Self::End {
                    version: rd_u64(&rec.body, 0)?,
                })
            }
            tag::SHM_SURFACE => Ok(Self::ShmSurface(ShmSurfaceDesc::decode(&rec.body)?)),
            tag::WINDOW_CLOSE => {
                if rec.body.len() != 4 {
                    return Err(WireError::LengthMismatch {
                        expected: 4,
                        actual: rec.body.len(),
                    });
                }
                Ok(Self::WindowClose {
                    window: rd_u32(&rec.body, 0)?,
                })
            }
            tag::CLIPBOARD => {
                let (window, text) = clipboard_record_decode(&rec.body)?;
                Ok(Self::Clipboard {
                    window,
                    text: text.to_owned(),
                })
            }
            tag::CURSOR => Ok(Self::Cursor(Cursor::decode(&rec.body)?)),
            tag::POINTER_LOCK => {
                let (window, on) = pointer_lock_decode(&rec.body)?;
                Ok(Self::PointerLock { window, on })
            }
            tag::RUMBLE => {
                let (pad, low, high) = rumble_decode(&rec.body)?;
                Ok(Self::Rumble { pad, low, high })
            }
            other => Err(WireError::UnknownTag(other)),
        }
    }

    pub fn to_record(&self) -> Result<Record, WireError> {
        match self {
            Self::Begin(b) => {
                b.validate()?;
                Record::new(tag::BEGIN, b.encode())
            }
            Self::Op(op_rec) => Record::new(tag::OP, op_rec.encode()?),
            Self::Blob(bytes) => Record::new(tag::BLOB, bytes.clone()),
            Self::End { version } => Record::new(tag::END, version.to_le_bytes().to_vec()),
            Self::ShmSurface(desc) => Record::new(tag::SHM_SURFACE, desc.encode()?),
            Self::WindowClose { window } => {
                Record::new(tag::WINDOW_CLOSE, window.to_le_bytes().to_vec())
            }
            Self::Clipboard { window, text } => {
                Record::new(tag::CLIPBOARD, clipboard_record_encode(*window, text)?)
            }
            Self::Cursor(c) => Record::new(tag::CURSOR, c.encode()?),
            Self::PointerLock { window, on } => {
                Record::new(tag::POINTER_LOCK, pointer_lock_encode(*window, *on).to_vec())
            }
            Self::Rumble { pad, low, high } => {
                Record::new(tag::RUMBLE, rumble_encode(*pad, *low, *high)?.to_vec())
            }
        }
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Option<Self>, WireError> {
        match try_read_record(r)? {
            Some(rec) => Self::decode_record(rec).map(Some),
            None => Ok(None),
        }
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<(), WireError> {
        let rec = self.to_record()?;
        write_record(w, rec.tag, &rec.body)
    }
}

/// Decoded host-to-guest FEN1 message.
#[derive(Debug, Clone, PartialEq)]
pub enum HostMessage {
    Ack(Ack),
    Input(InputEvent),
    HostClipboard { window: u32, text: String },
}

impl HostMessage {
    pub fn decode_record(rec: Record) -> Result<Self, WireError> {
        match rec.tag {
            tag::ACK => Ok(Self::Ack(Ack::decode(&rec.body)?)),
            tag::INPUT => Ok(Self::Input(InputEvent::decode(&rec.body)?)),
            tag::HOST_CLIPBOARD => {
                let (window, text) = clipboard_record_decode(&rec.body)?;
                Ok(Self::HostClipboard {
                    window,
                    text: text.to_owned(),
                })
            }
            other => Err(WireError::UnknownTag(other)),
        }
    }

    pub fn to_record(&self) -> Result<Record, WireError> {
        match self {
            Self::Ack(a) => Record::new(tag::ACK, a.encode().to_vec()),
            Self::Input(ev) => Record::new(tag::INPUT, ev.encode()?),
            Self::HostClipboard { window, text } => {
                Record::new(tag::HOST_CLIPBOARD, clipboard_record_encode(*window, text)?)
            }
        }
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Option<Self>, WireError> {
        match try_read_record(r)? {
            Some(rec) => Self::decode_record(rec).map(Some),
            None => Ok(None),
        }
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<(), WireError> {
        let rec = self.to_record()?;
        write_record(w, rec.tag, &rec.body)
    }
}

#[inline]
pub(crate) fn rd_u8(b: &[u8], off: usize) -> Result<u8, WireError> {
    b.get(off).copied().ok_or(WireError::Truncated {
        expected: off.saturating_add(1),
        actual: b.len(),
    })
}

#[inline]
pub(crate) fn rd_u16(b: &[u8], off: usize) -> Result<u16, WireError> {
    let end = off.checked_add(2).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 2] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(u16::from_le_bytes(arr))
}

#[inline]
pub(crate) fn rd_i16(b: &[u8], off: usize) -> Result<i16, WireError> {
    let end = off.checked_add(2).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 2] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(i16::from_le_bytes(arr))
}

#[inline]
pub(crate) fn rd_u32(b: &[u8], off: usize) -> Result<u32, WireError> {
    let end = off.checked_add(4).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(u32::from_le_bytes(arr))
}

#[inline]
pub(crate) fn rd_i32(b: &[u8], off: usize) -> Result<i32, WireError> {
    let end = off.checked_add(4).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(i32::from_le_bytes(arr))
}

#[inline]
pub(crate) fn rd_u64(b: &[u8], off: usize) -> Result<u64, WireError> {
    let end = off.checked_add(8).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(u64::from_le_bytes(arr))
}

#[inline]
pub(crate) fn rd_f32(b: &[u8], off: usize) -> Result<f32, WireError> {
    let end = off.checked_add(4).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(f32::from_le_bytes(arr))
}
