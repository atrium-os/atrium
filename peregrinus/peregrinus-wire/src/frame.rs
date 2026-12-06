//! FEN1 stream header and `len: u32 LE | tag: u8 | body` framing.

use std::io::{self, Read, Write};

use crate::{rd_u32, rd_u64, rd_u8, WireError, MAX_RECORD_BYTES};

/// Fenestra window stream magic ("FEN1").
pub const WINDOW_MAGIC: u32 = 0x4645_4e31;
/// Byte length of [`WindowHeader`].
pub const WINDOW_HEADER_LEN: usize = 16;

/// Window stream preamble (`magic u32 | window u32 | epoch u64`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowHeader {
    pub window: u32,
    pub epoch: u64,
}

impl WindowHeader {
    pub fn encode(&self) -> [u8; WINDOW_HEADER_LEN] {
        let mut b = [0u8; WINDOW_HEADER_LEN];
        b[0..4].copy_from_slice(&WINDOW_MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&self.window.to_le_bytes());
        b[8..16].copy_from_slice(&self.epoch.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() != WINDOW_HEADER_LEN {
            return Err(WireError::LengthMismatch {
                expected: WINDOW_HEADER_LEN,
                actual: b.len(),
            });
        }
        let magic = rd_u32(b, 0)?;
        if magic != WINDOW_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        Ok(Self {
            window: rd_u32(b, 4)?,
            epoch: rd_u64(b, 8)?,
        })
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Self, WireError> {
        let mut buf = [0u8; WINDOW_HEADER_LEN];
        r.read_exact(&mut buf)?;
        Self::decode(&buf)
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<(), WireError> {
        w.write_all(&self.encode())?;
        Ok(())
    }
}

/// Framed FEN1 wire record (`len: u32 LE | tag: u8 | body`, `len = 1 + body.len()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub tag: u8,
    pub body: Vec<u8>,
}

impl Record {
    pub fn new(tag: u8, body: Vec<u8>) -> Result<Self, WireError> {
        let total = 1usize
            .checked_add(body.len())
            .ok_or(WireError::Overflow("record length"))?;
        if total > MAX_RECORD_BYTES {
            return Err(WireError::RecordLength(total));
        }
        Ok(Self { tag, body })
    }

    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let len = 1usize
            .checked_add(self.body.len())
            .ok_or(WireError::Overflow("record length"))?;
        if len > MAX_RECORD_BYTES {
            return Err(WireError::RecordLength(len));
        }
        let len_u32 = u32::try_from(len).map_err(|_| WireError::RecordLength(len))?;
        let total = 4usize
            .checked_add(len)
            .ok_or(WireError::Overflow("frame length"))?;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&len_u32.to_le_bytes());
        out.push(self.tag);
        out.extend_from_slice(&self.body);
        Ok(out)
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<(), WireError> {
        write_record(w, self.tag, &self.body)
    }
}

/// Write a single framed FEN1 record (`len: u32 LE | tag: u8 | body`) synchronously.
pub fn write_record<W: Write>(w: &mut W, tag: u8, body: &[u8]) -> Result<(), WireError> {
    let len = 1usize
        .checked_add(body.len())
        .ok_or(WireError::Overflow("record length"))?;
    if len > MAX_RECORD_BYTES {
        return Err(WireError::RecordLength(len));
    }
    let len_u32 = u32::try_from(len).map_err(|_| WireError::RecordLength(len))?;
    let mut header = [0u8; 5];
    header[0..4].copy_from_slice(&len_u32.to_le_bytes());
    header[4] = tag;
    w.write_all(&header)?;
    if !body.is_empty() {
        w.write_all(body)?;
    }
    Ok(())
}

/// Read a single framed FEN1 record synchronously, returning `Ok(None)` only on a
/// clean EOF before the first header byte.
///
/// Validates `1 <= len <= MAX_RECORD_BYTES` before allocating the body buffer.
pub fn try_read_record<R: Read>(r: &mut R) -> Result<Option<Record>, WireError> {
    let mut hdr = [0u8; 4];
    let mut got = 0usize;
    while got < 4 {
        let dst = hdr
            .get_mut(got..)
            .ok_or(WireError::Overflow("header offset"))?;
        match r.read(dst) {
            Ok(0) => {
                if got == 0 {
                    return Ok(None);
                }
                return Err(WireError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF inside FEN1 record length",
                )));
            }
            Ok(n) => got = got.saturating_add(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(WireError::Io(e)),
        }
    }

    let len_u32 = u32::from_le_bytes(hdr);
    let len = usize::try_from(len_u32).map_err(|_| WireError::Overflow("record length"))?;
    if len == 0 || len > MAX_RECORD_BYTES {
        return Err(WireError::RecordLength(len));
    }

    let mut tag_buf = [0u8; 1];
    r.read_exact(&mut tag_buf)?;
    let body_len = len - 1;
    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        r.read_exact(&mut body)?;
    }
    Ok(Some(Record {
        tag: tag_buf[0],
        body,
    }))
}

/// Read a single framed FEN1 record synchronously, failing on EOF.
pub fn read_record<R: Read>(r: &mut R) -> Result<Record, WireError> {
    match try_read_record(r)? {
        Some(rec) => Ok(rec),
        None => Err(WireError::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "EOF before FEN1 record",
        ))),
    }
}

/// Maximum buffered bytes allowed inside [`RecordDecoder`].
const MAX_DECODER_BUFFER: usize = 4 + MAX_RECORD_BYTES;

/// Incremental bounded decoder for `len: u32 LE | tag: u8 | body` records.
#[derive(Default, Debug)]
pub struct RecordDecoder {
    buf: Vec<u8>,
}

impl RecordDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Feed a chunk of bytes and decode any complete records.
    ///
    /// Rejects invalid `len == 0` or `len > MAX_RECORD_BYTES` before buffering an
    /// oversized frame.
    pub fn push(&mut self, mut chunk: &[u8]) -> Result<Vec<Record>, WireError> {
        let mut out = Vec::new();
        while !chunk.is_empty() {
            // If we have fewer than 4 bytes buffered, top up only up to 4 bytes first
            // so we can validate the length prefix before buffering a whole chunk.
            if self.buf.len() < 4 {
                let need = 4 - self.buf.len();
                let take = need.min(chunk.len());
                let (head, rest) = chunk.split_at(take);
                self.buf.extend_from_slice(head);
                chunk = rest;
                if self.buf.len() < 4 {
                    break;
                }
            }

            let len_u32 = rd_u32(&self.buf, 0)?;
            let len = usize::try_from(len_u32).map_err(|_| WireError::Overflow("record length"))?;
            if len == 0 || len > MAX_RECORD_BYTES {
                self.buf.clear();
                return Err(WireError::RecordLength(len));
            }
            let frame_len = 4usize
                .checked_add(len)
                .ok_or(WireError::Overflow("frame length"))?;
            if frame_len > MAX_DECODER_BUFFER {
                self.buf.clear();
                return Err(WireError::RecordLength(len));
            }

            if self.buf.len() < frame_len {
                let need = frame_len - self.buf.len();
                let take = need.min(chunk.len());
                let (part, rest) = chunk.split_at(take);
                self.buf.extend_from_slice(part);
                chunk = rest;
                if self.buf.len() < frame_len {
                    break;
                }
            }

            let tag = rd_u8(&self.buf, 4)?;
            let body_slice = self
                .buf
                .get(5..frame_len)
                .ok_or(WireError::Truncated {
                    expected: frame_len,
                    actual: self.buf.len(),
                })?;
            let body = body_slice.to_vec();
            self.buf.drain(..frame_len);
            out.push(Record { tag, body });
        }
        Ok(out)
    }
}
