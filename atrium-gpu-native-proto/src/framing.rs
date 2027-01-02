//! Bounded little-endian wire framing, opcodes, and checked reader/writer.

use std::io::{Read, Write};

use crate::error::{ProtoError, Result};
use crate::{FRAME_HEADER_BYTES, MAX_FRAME_BYTES, PROTOCOL_MAGIC, PROTOCOL_VERSION};

/// Wire opcode carried in bytes `6..8` of the 12-byte LE frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum Opcode {
    // Requests (0x0001..=0x0017, 23 ops)
    Handshake = 0x0001,
    CreateBuffer = 0x0002,
    WriteBuffer = 0x0003,
    DestroyBuffer = 0x0004,
    CreateTexture = 0x0005,
    UploadTextureChunk = 0x0006,
    CreateTextureGroup = 0x0007,
    DestroyTexture = 0x0008,
    CreateShadowTarget = 0x0009,
    LoadCompiledPipeline = 0x000A,
    MakeReady = 0x000B,
    SetReadback = 0x000C,
    RenderPass = 0x000D,
    ReadColour = 0x000E,
    ReadVisibility = 0x000F,
    ReadShown = 0x0010,
    ExportShare = 0x0011,
    SetTiming = 0x0012,
    GetTiming = 0x0013,
    Shutdown = 0x0014,
    GetTargetBudget = 0x0015,
    SetRenderScale = 0x0016,
    SetVisbuf = 0x0017,
    LookupShader = 0x0018,

    // Responses (0x8000..=0x80FF, 13 ops)
    ReplyOk = 0x8000,
    ReplyHandshake = 0x8001,
    ReplyMakeReady = 0x800B,
    ReplyRenderPass = 0x800D,
    ReplyReadColour = 0x800E,
    ReplyReadVisibility = 0x800F,
    ReplyReadShown = 0x8010,
    ReplyExportShare = 0x8011,
    ReplySetTiming = 0x8012,
    ReplyGetTiming = 0x8013,
    ReplyTargetBudget = 0x8015,
    ReplyLookupShader = 0x8018,
    ReplyError = 0x80FF,
}

impl Opcode {
    /// Decode a wire `u16` opcode, rejecting any unknown value.
    pub fn from_u16(raw: u16) -> Result<Self> {
        match raw {
            0x0001 => Ok(Self::Handshake),
            0x0002 => Ok(Self::CreateBuffer),
            0x0003 => Ok(Self::WriteBuffer),
            0x0004 => Ok(Self::DestroyBuffer),
            0x0005 => Ok(Self::CreateTexture),
            0x0006 => Ok(Self::UploadTextureChunk),
            0x0007 => Ok(Self::CreateTextureGroup),
            0x0008 => Ok(Self::DestroyTexture),
            0x0009 => Ok(Self::CreateShadowTarget),
            0x000A => Ok(Self::LoadCompiledPipeline),
            0x000B => Ok(Self::MakeReady),
            0x000C => Ok(Self::SetReadback),
            0x000D => Ok(Self::RenderPass),
            0x000E => Ok(Self::ReadColour),
            0x000F => Ok(Self::ReadVisibility),
            0x0010 => Ok(Self::ReadShown),
            0x0011 => Ok(Self::ExportShare),
            0x0012 => Ok(Self::SetTiming),
            0x0013 => Ok(Self::GetTiming),
            0x0014 => Ok(Self::Shutdown),
            0x0015 => Ok(Self::GetTargetBudget),
            0x0016 => Ok(Self::SetRenderScale),
            0x0017 => Ok(Self::SetVisbuf),
            0x0018 => Ok(Self::LookupShader),
            0x8000 => Ok(Self::ReplyOk),
            0x8001 => Ok(Self::ReplyHandshake),
            0x800B => Ok(Self::ReplyMakeReady),
            0x800D => Ok(Self::ReplyRenderPass),
            0x800E => Ok(Self::ReplyReadColour),
            0x800F => Ok(Self::ReplyReadVisibility),
            0x8010 => Ok(Self::ReplyReadShown),
            0x8011 => Ok(Self::ReplyExportShare),
            0x8012 => Ok(Self::ReplySetTiming),
            0x8013 => Ok(Self::ReplyGetTiming),
            0x8015 => Ok(Self::ReplyTargetBudget),
            0x8018 => Ok(Self::ReplyLookupShader),
            0x80FF => Ok(Self::ReplyError),
            other => Err(ProtoError::UnknownOpcode(other)),
        }
    }

    /// True if this opcode is a client-to-executor request.
    pub fn is_request(self) -> bool {
        (self as u16) < 0x8000
    }

    /// True if this opcode is an executor-to-client response.
    pub fn is_response(self) -> bool {
        (self as u16) >= 0x8000
    }
}

/// Decoded 12-byte little-endian `AGNP` frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub version: u16,
    pub op: Opcode,
    pub len: u32,
}

/// Encode a 12-byte little-endian frame header after checking `len <= MAX_FRAME_BYTES`.
pub fn encode_header(op: Opcode, len: usize) -> Result<[u8; FRAME_HEADER_BYTES]> {
    if len > MAX_FRAME_BYTES {
        return Err(ProtoError::FrameTooLarge {
            len: u32::try_from(len).unwrap_or(u32::MAX),
            max: MAX_FRAME_BYTES as u32,
        });
    }
    let len_u32 = u32::try_from(len).map_err(|_| ProtoError::FrameTooLarge {
        len: u32::MAX,
        max: MAX_FRAME_BYTES as u32,
    })?;
    let mut hdr = [0u8; FRAME_HEADER_BYTES];
    hdr[0..4].copy_from_slice(&PROTOCOL_MAGIC);
    hdr[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    hdr[6..8].copy_from_slice(&(op as u16).to_le_bytes());
    hdr[8..12].copy_from_slice(&len_u32.to_le_bytes());
    Ok(hdr)
}

/// Validate and decode a 12-byte little-endian frame header without allocating.
pub fn decode_header(bytes: &[u8]) -> Result<FrameHeader> {
    if bytes.len() < FRAME_HEADER_BYTES {
        return Err(ProtoError::Truncated {
            needed: FRAME_HEADER_BYTES,
            remaining: bytes.len(),
        });
    }
    let magic: [u8; 4] = bytes
        .get(0..4)
        .and_then(|s| s.try_into().ok())
        .ok_or(ProtoError::Truncated {
            needed: 4,
            remaining: bytes.len(),
        })?;
    if magic != PROTOCOL_MAGIC {
        return Err(ProtoError::BadMagic(magic));
    }
    let version = u16::from_le_bytes(
        bytes
            .get(4..6)
            .and_then(|s| s.try_into().ok())
            .ok_or(ProtoError::Truncated {
                needed: 6,
                remaining: bytes.len(),
            })?,
    );
    if version != PROTOCOL_VERSION {
        return Err(ProtoError::UnsupportedVersion(version));
    }
    let op_raw = u16::from_le_bytes(
        bytes
            .get(6..8)
            .and_then(|s| s.try_into().ok())
            .ok_or(ProtoError::Truncated {
                needed: 8,
                remaining: bytes.len(),
            })?,
    );
    let op = Opcode::from_u16(op_raw)?;
    let len = u32::from_le_bytes(
        bytes
            .get(8..12)
            .and_then(|s| s.try_into().ok())
            .ok_or(ProtoError::Truncated {
                needed: 12,
                remaining: bytes.len(),
            })?,
    );
    if (len as usize) > MAX_FRAME_BYTES {
        return Err(ProtoError::FrameTooLarge {
            len,
            max: MAX_FRAME_BYTES as u32,
        });
    }
    Ok(FrameHeader { version, op, len })
}

/// Read one complete bounded `AGNP` frame from `r`.
///
/// The 12-byte header is validated BEFORE allocating the payload buffer.
pub fn read_frame<R: Read>(r: &mut R) -> Result<(FrameHeader, Vec<u8>)> {
    let mut hdr_bytes = [0u8; FRAME_HEADER_BYTES];
    r.read_exact(&mut hdr_bytes)?;
    let hdr = decode_header(&hdr_bytes)?;
    let mut payload = vec![0u8; hdr.len as usize];
    if !payload.is_empty() {
        r.read_exact(&mut payload)?;
    }
    Ok((hdr, payload))
}

/// Write one complete bounded `AGNP` frame to `w`.
pub fn write_frame<W: Write>(w: &mut W, op: Opcode, payload: &[u8]) -> Result<()> {
    let hdr = encode_header(op, payload.len())?;
    w.write_all(&hdr)?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    Ok(())
}

/// Checked cursor over an immutable byte slice (zero panics, zero unchecked slicing).
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub(crate) fn ensure_eof(&self) -> Result<()> {
        let rem = self.remaining();
        if rem != 0 {
            return Err(ProtoError::TrailingBytes(rem));
        }
        Ok(())
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(ProtoError::ArithmeticOverflow("reader position"))?;
        let slice = self.buf.get(self.pos..end).ok_or(ProtoError::Truncated {
            needed: n,
            remaining: self.remaining(),
        })?;
        self.pos = end;
        Ok(slice)
    }

    pub(crate) fn read_fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        let s = self.take(N)?;
        s.try_into().map_err(|_| ProtoError::Truncated {
            needed: N,
            remaining: s.len(),
        })
    }

    pub(crate) fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_fixed::<1>()?[0])
    }

    pub(crate) fn read_bool(&mut self) -> Result<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(ProtoError::InvalidTag {
                what: "bool",
                value: u32::from(other),
            }),
        }
    }

    pub(crate) fn read_u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.read_fixed::<2>()?))
    }

    pub(crate) fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.read_fixed::<4>()?))
    }

    pub(crate) fn read_u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.read_fixed::<8>()?))
    }

    pub(crate) fn read_f32(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.read_fixed::<4>()?))
    }

    pub(crate) fn read_f64(&mut self) -> Result<f64> {
        Ok(f64::from_le_bytes(self.read_fixed::<8>()?))
    }

    pub(crate) fn read_bytes_capped(&mut self, cap: usize, what: &'static str) -> Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        if len > cap {
            return Err(ProtoError::CapExceeded {
                what,
                got: len as u64,
                max: cap as u64,
            });
        }
        let s = self.take(len)?;
        Ok(s.to_vec())
    }

    pub(crate) fn read_string_capped(&mut self, cap: usize, what: &'static str) -> Result<String> {
        let bytes = self.read_bytes_capped(cap, what)?;
        String::from_utf8(bytes).map_err(|_| ProtoError::InvalidUtf8(what))
    }

    pub(crate) fn read_option<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<Option<T>> {
        if self.read_bool()? {
            Ok(Some(f(self)?))
        } else {
            Ok(None)
        }
    }

    /// Decode a length-prefixed vector, checking BOTH `count <= cap` AND
    /// `count * min_elem_bytes <= remaining` BEFORE `Vec::with_capacity`.
    pub(crate) fn read_vec_capped<T>(
        &mut self,
        cap: usize,
        min_elem_bytes: usize,
        what: &'static str,
        mut f: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let count = self.read_u32()? as usize;
        if count > cap {
            return Err(ProtoError::CapExceeded {
                what,
                got: count as u64,
                max: cap as u64,
            });
        }
        let min_bytes = count
            .checked_mul(min_elem_bytes.max(1))
            .ok_or(ProtoError::ArithmeticOverflow(what))?;
        if min_bytes > self.remaining() {
            return Err(ProtoError::Truncated {
                needed: min_bytes,
                remaining: self.remaining(),
            });
        }
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(f(self)?);
        }
        Ok(out)
    }
}

/// Bounded little-endian serializer enforcing an explicit ceiling on every write.
pub(crate) struct Writer {
    buf: Vec<u8>,
    max_bytes: usize,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self::with_max_bytes(MAX_FRAME_BYTES)
    }

    pub(crate) fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_bytes,
        }
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    fn reserve_checked(&mut self, add: usize) -> Result<()> {
        let new_len = self
            .buf
            .len()
            .checked_add(add)
            .ok_or(ProtoError::ArithmeticOverflow("writer length"))?;
        if new_len > self.max_bytes {
            return Err(ProtoError::FrameTooLarge {
                len: u32::try_from(new_len).unwrap_or(u32::MAX),
                max: u32::try_from(self.max_bytes).unwrap_or(u32::MAX),
            });
        }
        Ok(())
    }

    pub(crate) fn write_raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.reserve_checked(bytes.len())?;
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    pub(crate) fn write_u8(&mut self, v: u8) -> Result<()> {
        self.write_raw(&[v])
    }

    pub(crate) fn write_bool(&mut self, v: bool) -> Result<()> {
        self.write_u8(u8::from(v))
    }

    pub(crate) fn write_u16(&mut self, v: u16) -> Result<()> {
        self.write_raw(&v.to_le_bytes())
    }

    pub(crate) fn write_u32(&mut self, v: u32) -> Result<()> {
        self.write_raw(&v.to_le_bytes())
    }

    pub(crate) fn write_u64(&mut self, v: u64) -> Result<()> {
        self.write_raw(&v.to_le_bytes())
    }

    pub(crate) fn write_f32(&mut self, v: f32) -> Result<()> {
        self.write_raw(&v.to_le_bytes())
    }

    pub(crate) fn write_f64(&mut self, v: f64) -> Result<()> {
        self.write_raw(&v.to_le_bytes())
    }

    pub(crate) fn write_bytes_capped(
        &mut self,
        bytes: &[u8],
        cap: usize,
        what: &'static str,
    ) -> Result<()> {
        if bytes.len() > cap {
            return Err(ProtoError::CapExceeded {
                what,
                got: bytes.len() as u64,
                max: cap as u64,
            });
        }
        let len = u32::try_from(bytes.len()).map_err(|_| ProtoError::CapExceeded {
            what,
            got: bytes.len() as u64,
            max: u32::MAX as u64,
        })?;
        self.write_u32(len)?;
        self.write_raw(bytes)
    }

    pub(crate) fn write_string_capped(
        &mut self,
        s: &str,
        cap: usize,
        what: &'static str,
    ) -> Result<()> {
        self.write_bytes_capped(s.as_bytes(), cap, what)
    }

    pub(crate) fn write_option<T>(
        &mut self,
        opt: &Option<T>,
        f: impl FnOnce(&mut Self, &T) -> Result<()>,
    ) -> Result<()> {
        match opt {
            Some(v) => {
                self.write_bool(true)?;
                f(self, v)
            }
            None => self.write_bool(false),
        }
    }

    pub(crate) fn write_vec_capped<T>(
        &mut self,
        items: &[T],
        cap: usize,
        what: &'static str,
        mut f: impl FnMut(&mut Self, &T) -> Result<()>,
    ) -> Result<()> {
        if items.len() > cap {
            return Err(ProtoError::CapExceeded {
                what,
                got: items.len() as u64,
                max: cap as u64,
            });
        }
        let len = u32::try_from(items.len()).map_err(|_| ProtoError::CapExceeded {
            what,
            got: items.len() as u64,
            max: u32::MAX as u64,
        })?;
        self.write_u32(len)?;
        for item in items {
            f(self, item)?;
        }
        Ok(())
    }
}
