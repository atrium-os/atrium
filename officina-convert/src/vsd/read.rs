//! Clean-room hardened Visio binary (`.vsd`, v6 and v11) reader
//! (docs/spec/officina-diagram.md §4.1, §4.3, §9 D6).
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker. Uses `crate::cfb::Cfb` to open the OLE2 compound
//! file and parse the `VisioDocument` stream (plus optional
//! `\x05SummaryInformation` metadata).
//!
//! Security & hostile-input guarantees (enforced before allocation):
//! - `MAX_VSD_INPUT_BYTES = 128 MiB` container ceiling
//! - `MAX_VSD_STREAM_BYTES = 64 MiB` per-stream and document-wide decompressed cap
//! - Bounded Visio 4096-byte ring-buffer LZSS decompressor with expansion ratio
//!   guard and zero panics on truncated/corrupt backreferences
//! - Trailer pointer-chain cycle guard (`HashSet<u32>`) + `MAX_VSD_POINTERS = 65_536`
//! - Every §4.3 ceiling (`MAX_PAGES`, `MAX_SHAPES_PER_PAGE`, `MAX_MASTERS`,
//!   `MAX_STYLESHEETS`, `MAX_GROUP_DEPTH`, `MAX_INHERIT_DEPTH`, `MAX_GEOM_SECTIONS`,
//!   `MAX_GEOM_ROWS`, `MAX_CTRL_PTS`, `MAX_CONNECTS`, `MAX_LAYERS`,
//!   `MAX_PROPS_PER_SHAPE`, `MAX_TEXT_PER_SHAPE`, strict `NaN`/`Inf` rejection)
//! - Amortized O(1) unique shape ID allocation (`alloc_unique_shape_id`)
//! - Structured `Report` notes: `Kind::Inert` for VBA storages / embedded OLE
//!   objects (never executed/activated), `Kind::Approximate` for unmodeled legacy
//!   chunks/streams — zero silent drops.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use officina_diagram::model::*;
use officina_diagram::units::PT_PER_IN;

use super::{VSD_SIGNATURE, VSD_VERSION_11, VSD_VERSION_6};
use crate::cfb::{Cfb, CfbError};
use crate::raster;
use crate::report::{Kind, Report};
use crate::vsdx::read::{alloc_unique_shape_id, sniff_mime, truncate_str};

/// Maximum accepted `.vsd` OLE2 container input size (`128 MiB`).
pub const MAX_VSD_INPUT_BYTES: usize = 128 << 20;
/// Maximum uncompressed/decompressed byte size of a VSD stream (`64 MiB`).
pub const MAX_VSD_STREAM_BYTES: usize = 64 << 20;
/// Maximum cumulative decompressed/materialized stream bytes per document (`64 MiB`).
const MAX_VSD_TOTAL_DECOMPRESSED: usize = 64 << 20;
/// Maximum total trailer / sub-stream pointers walked across a document.
pub const MAX_VSD_POINTERS: usize = 65_536;
/// Maximum recursion depth for nested pointer list streams.
const MAX_PTR_DEPTH: usize = 16;
/// Maximum binary chunks processed inside a single stream.
const MAX_CHUNKS_PER_STREAM: usize = 500_000;
/// Maximum palette / font face entries accepted.
const MAX_PALETTE: usize = 4_096;
/// Wire-compatible text run limit matching `officina-diagram/src/native.rs`.
const MAX_TEXT_RUNS: usize = 65_536;
/// Maximum OLE property set sections / properties inspected in `SummaryInformation`.
const MAX_OLEPS_SECTIONS: usize = 16;
const MAX_OLEPS_PROPS: usize = 256;

// ── Visio LZSS Ring-Buffer Constants ─────────────────────────────────────────

const RING_SIZE: usize = 4_096;
const RING_MASK: usize = 0x0FFF;
/// Classic 4096-byte LZSS ring initial write cursor (`4096 - 18 = 0x0FEE`),
/// mathematically isomorphic to cursor `0` with `+18 mod 4096` read offset.
const RING_INIT_POS: usize = 0x0FEE;
/// Compression ratio guard against LZSS decompression bombs (for outputs > 1 MiB).
const MAX_LZSS_RATIO: usize = 8;
const LZSS_RATIO_MIN_OUT: usize = 1 << 20;

// ── Visio Binary Pointer Format Flags ────────────────────────────────────────

/// Pointer format bit 1: stream bytes are LZSS-compressed.
pub const PTR_FMT_COMPRESSED: u16 = 0x0002;
/// Pointer format high nibble 4: binary chunk stream.
pub const PTR_FMT_CHUNK_STREAM: u16 = 0x0040;
/// Pointer format high nibble 5: nested pointer list stream.
pub const PTR_FMT_POINTER_LIST: u16 = 0x0050;

/// Sentinel "none" ID used in binary VSD records.
pub const NO_ID: u32 = 0xFFFF_FFFF;

/// Binary VSD stream type IDs (carried in `Pointer::ptr_type`).
pub mod stream_type {
    pub const TRAILER: u32 = 0x0014;
    pub const PAGES: u32 = 0x0015;
    pub const PAGE: u32 = 0x0016;
    pub const MASTERS: u32 = 0x0017;
    pub const MASTER: u32 = 0x0018;
    pub const STYLESHEETS: u32 = 0x001A;
    pub const COLORS: u32 = 0x001C;
    pub const FONT_NAMES: u32 = 0x001E;
    pub const DOCUMENT: u32 = 0x001F;
    pub const FOREIGN_DATA: u32 = 0x0023;
    pub const SHAPES: u32 = 0x0027;
    pub const CONNECTS: u32 = 0x0028;
    pub const LAYERS: u32 = 0x0029;
    pub const PAGE_SHEET: u32 = 0x0031;
}

/// Binary VSD chunk type IDs (carried in 19-byte chunk headers).
pub mod chunk_type {
    pub const PAGE: u32 = 0x0015;
    pub const COLORS: u32 = 0x0016;
    pub const MASTER: u32 = 0x0018;
    pub const FONT_IX: u32 = 0x0019;
    pub const FACE_NAME: u32 = 0x001E;
    pub const STYLESHEET: u32 = 0x0046;
    pub const GROUP: u32 = 0x0048;
    pub const SHAPE: u32 = 0x004A;
    pub const GUIDE: u32 = 0x004D;
    pub const FOREIGN: u32 = 0x004E;
    pub const LAYER_LIST: u32 = 0x0066;
    pub const CONNECT_LIST: u32 = 0x0067;
    pub const PROP_LIST: u32 = 0x0068;
    pub const GEOM: u32 = 0x006A;
    pub const CHAR_LIST: u32 = 0x006B;
    pub const PARA_LIST: u32 = 0x006C;
    pub const LINE: u32 = 0x0085;
    pub const FILL: u32 = 0x0086;
    pub const TEXT_BLOCK: u32 = 0x0087;
    pub const TEXT_XFORM: u32 = 0x0088;
    pub const TEXT: u32 = 0x0089;
    pub const CHAR_IX: u32 = 0x008A;
    pub const PARA_IX: u32 = 0x008B;
    pub const PAGE_PROPS: u32 = 0x008C;
    pub const CONNECT: u32 = 0x008D;
    pub const PROP: u32 = 0x008E;
    pub const CONNECTION: u32 = 0x008F;
    pub const FOREIGN_DATA: u32 = 0x0090;
    pub const XFORM: u32 = 0x0092;
    pub const XFORM_1D: u32 = 0x0093;
    pub const LAYER: u32 = 0x009B;
    pub const LAYER_MEM: u32 = 0x00A1;
    pub const MOVE_TO: u32 = 0x00A5;
    pub const LINE_TO: u32 = 0x00A6;
    pub const ARC_TO: u32 = 0x00A7;
    pub const INFINITE_LINE: u32 = 0x00A8;
    pub const ELLIPSE: u32 = 0x00AB;
    pub const ELLIPTICAL_ARC_TO: u32 = 0x00AC;
    pub const SPLINE_START: u32 = 0x00AD;
    pub const SPLINE_KNOT: u32 = 0x00AE;
    pub const POLYLINE_TO: u32 = 0x00C1;
    pub const NURBS_TO: u32 = 0x00C3;
    pub const REL_MOVE_TO: u32 = 0x00C4;
    pub const REL_LINE_TO: u32 = 0x00C5;
    pub const REL_CUB_BEZ_TO: u32 = 0x00C6;
    pub const REL_QUAD_BEZ_TO: u32 = 0x00C7;
    pub const REL_ELLIPTICAL_ARC_TO: u32 = 0x00C8;
    pub const MISC: u32 = 0x00C9;
    pub const PAGE_LAYOUT: u32 = 0x00CA;
}

/// Errors returned while parsing a binary `.vsd` file.
#[derive(Debug)]
pub enum VsdError {
    Cfb(CfbError),
    UnsupportedVersion(u8),
    Bad(String),
    Limit(String),
}

impl fmt::Display for VsdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VsdError::Cfb(e) => write!(f, "{e}"),
            VsdError::UnsupportedVersion(v) => {
                write!(f, "unsupported Visio binary version {v} (supported: 6, 11)")
            }
            VsdError::Bad(e) => write!(f, "not a VSD drawing this can read: {e}"),
            VsdError::Limit(e) => write!(f, "VSD limit exceeded: {e}"),
        }
    }
}

impl std::error::Error for VsdError {}

impl From<CfbError> for VsdError {
    fn from(e: CfbError) -> Self {
        VsdError::Cfb(e)
    }
}

/// Statistics and structured fidelity report returned alongside a read diagram.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub version: u8,
    pub pages: u64,
    pub shapes: u64,
    pub masters: u64,
    pub media: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VsdVersion {
    V6,
    V11,
}

impl VsdVersion {
    fn as_u8(self) -> u8 {
        match self {
            VsdVersion::V6 => VSD_VERSION_6,
            VsdVersion::V11 => VSD_VERSION_11,
        }
    }

    fn ptr_size(self) -> usize {
        match self {
            VsdVersion::V6 => 16,
            VsdVersion::V11 => 18,
        }
    }

    fn is_utf16(self) -> bool {
        matches!(self, VsdVersion::V11)
    }
}

#[derive(Debug, Clone, Copy)]
struct Pointer {
    ptr_type: u32,
    offset: u32,
    length: u32,
    format: u16,
}

impl Pointer {
    fn is_compressed(self) -> bool {
        (self.format & PTR_FMT_COMPRESSED) != 0
    }

    fn is_pointer_list(self) -> bool {
        (self.format & 0x00F0) == PTR_FMT_POINTER_LIST
    }
}

#[derive(Debug, Clone, Copy)]
struct Chunk<'a> {
    chunk_type: u32,
    id: u32,
    _list: u32,
    level: u16,
    _flags: u8,
    data: &'a [u8],
}

// ── Public Entry Point ───────────────────────────────────────────────────────

/// Reads a legacy binary Visio Drawing (`.vsd`, v6 or v11) from an OLE2 CFB container.
pub fn read(data: &[u8]) -> Result<(Diagram, Loaded), VsdError> {
    if data.len() > MAX_VSD_INPUT_BYTES {
        return Err(VsdError::Limit(format!(
            "VSD input exceeds {} MiB limit",
            MAX_VSD_INPUT_BYTES >> 20
        )));
    }
    let cfb = Cfb::open(data)?;

    let mut reader = VsdReader::new();
    reader.scan_inert_entries(&cfb);

    if let Ok(summary) = cfb.stream("\x05SummaryInformation") {
        if let Some(title) = parse_summary_title(&summary) {
            if !title.is_empty() {
                reader.doc.title = truncate_str(&title, MAX_NAME_BYTES);
            }
        }
    }

    if !cfb.has("VisioDocument") {
        return Err(VsdError::Bad("missing VisioDocument stream".into()));
    }
    let visio_stream = cfb.stream("VisioDocument")?;
    if visio_stream.len() > MAX_VSD_STREAM_BYTES {
        return Err(VsdError::Limit("VisioDocument stream exceeds 64 MiB limit".into()));
    }

    let (version, trailer_ptr) = parse_header(&visio_stream)?;
    reader.version = version;
    reader.loaded.version = version.as_u8();

    reader.parse_document(&visio_stream, trailer_ptr)?;
    Ok((reader.doc, reader.loaded))
}

// ── Bounded Primitive Readers ────────────────────────────────────────────────

fn read_u8(b: &[u8], off: usize) -> Result<u8, VsdError> {
    b.get(off)
        .copied()
        .ok_or_else(|| VsdError::Bad("unexpected end of VSD data (u8)".into()))
}

fn read_u16(b: &[u8], off: usize) -> Result<u16, VsdError> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| VsdError::Bad("offset overflow (u16)".into()))?;
    let s = b
        .get(off..end)
        .ok_or_else(|| VsdError::Bad("unexpected end of VSD data (u16)".into()))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(b: &[u8], off: usize) -> Result<u32, VsdError> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| VsdError::Bad("offset overflow (u32)".into()))?;
    let s = b
        .get(off..end)
        .ok_or_else(|| VsdError::Bad("unexpected end of VSD data (u32)".into()))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i32(b: &[u8], off: usize) -> Result<i32, VsdError> {
    Ok(read_u32(b, off)? as i32)
}

fn read_f64(b: &[u8], off: usize) -> Result<f64, VsdError> {
    let end = off
        .checked_add(8)
        .ok_or_else(|| VsdError::Bad("offset overflow (f64)".into()))?;
    let s = b
        .get(off..end)
        .ok_or_else(|| VsdError::Bad("unexpected end of VSD data (f64)".into()))?;
    let v = f64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]);
    if !v.is_finite() {
        return Err(VsdError::Bad("non-finite IEEE-754 float in VSD record".into()));
    }
    Ok(v)
}

fn decode_utf16le_bounded(bytes: &[u8], max_utf8_bytes: usize) -> String {
    let mut out = String::new();
    let units = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]));
    for ch in char::decode_utf16(units) {
        let c = ch.unwrap_or('\u{FFFD}');
        if c == '\0' {
            break;
        }
        if out.len().saturating_add(c.len_utf8()) > max_utf8_bytes {
            break;
        }
        out.push(c);
    }
    out
}

fn decode_legacy_8bit_bounded(bytes: &[u8], max_utf8_bytes: usize) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let slice = &bytes[..end];
    if let Ok(s) = std::str::from_utf8(slice) {
        return truncate_str(s, max_utf8_bytes);
    }
    // Windows-1252 fallback for non-UTF-8 Visio v6 strings.
    let mut out = String::new();
    for &b in slice {
        let c = cp1252_char(b);
        if out.len().saturating_add(c.len_utf8()) > max_utf8_bytes {
            break;
        }
        out.push(c);
    }
    out
}

fn cp1252_char(b: u8) -> char {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}',
        '\u{017D}', '\u{FFFD}', '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
    ];
    match b {
        0x80..=0x9F => HIGH[(b - 0x80) as usize],
        _ => b as char,
    }
}

/// Reads a `u16` byte-length-prefixed string starting at `off`, returning `(string, next_off)`.
fn read_len_str(
    b: &[u8],
    off: usize,
    version: VsdVersion,
    max_utf8_bytes: usize,
) -> Result<(String, usize), VsdError> {
    if off >= b.len() {
        return Ok((String::new(), off));
    }
    let byte_len = read_u16(b, off)? as usize;
    let start = off
        .checked_add(2)
        .ok_or_else(|| VsdError::Bad("string offset overflow".into()))?;
    let end = start
        .checked_add(byte_len)
        .ok_or_else(|| VsdError::Bad("string length overflow".into()))?;
    let raw = b
        .get(start..end)
        .ok_or_else(|| VsdError::Bad("truncated length-prefixed VSD string".into()))?;
    let s = if version.is_utf16() {
        decode_utf16le_bounded(raw, max_utf8_bytes)
    } else {
        decode_legacy_8bit_bounded(raw, max_utf8_bytes)
    };
    Ok((s, end))
}

// ── Visio Binary Header & Pointer Parsing ────────────────────────────────────

fn parse_header(stream: &[u8]) -> Result<(VsdVersion, Pointer), VsdError> {
    if stream.len() < 0x34 {
        return Err(VsdError::Bad("VisioDocument header shorter than 52 bytes".into()));
    }
    if stream.get(..VSD_SIGNATURE.len()) != Some(VSD_SIGNATURE.as_slice()) {
        return Err(VsdError::Bad("invalid VisioDocument signature".into()));
    }
    let ver_byte = read_u8(stream, 0x1A)?;
    let version = match ver_byte {
        VSD_VERSION_6 => VsdVersion::V6,
        VSD_VERSION_11 => VsdVersion::V11,
        other => return Err(VsdError::UnsupportedVersion(other)),
    };
    let trailer = parse_pointer(stream, 0x24, version)?;
    Ok((version, trailer))
}

fn parse_pointer(b: &[u8], off: usize, version: VsdVersion) -> Result<Pointer, VsdError> {
    let end = off
        .checked_add(version.ptr_size())
        .ok_or_else(|| VsdError::Bad("pointer offset overflow".into()))?;
    if end > b.len() {
        return Err(VsdError::Bad("truncated VSD pointer record".into()));
    }
    match version {
        VsdVersion::V11 => {
            let ptr_type = read_u32(b, off)?;
            let _address = read_u32(b, off + 4)?;
            let offset = read_u32(b, off + 8)?;
            let length = read_u32(b, off + 12)?;
            let format = read_u16(b, off + 16)?;
            Ok(Pointer { ptr_type, offset, length, format })
        }
        VsdVersion::V6 => {
            let ptr_type = read_u32(b, off)?;
            let format = read_u16(b, off + 4)?;
            let _list_id = read_u16(b, off + 6)?;
            let offset = read_u32(b, off + 8)?;
            let length = read_u32(b, off + 12)?;
            Ok(Pointer { ptr_type, offset, length, format })
        }
    }
}

fn parse_pointer_list(buf: &[u8], version: VsdVersion) -> Result<Vec<Pointer>, VsdError> {
    if buf.len() < 4 {
        return Err(VsdError::Bad("truncated pointer list stream".into()));
    }
    let list_off = read_u32(buf, 0)? as usize;
    let count = read_u32(buf, list_off)? as usize;
    let _shift_count = read_u32(buf, list_off.checked_add(4).ok_or_else(|| {
        VsdError::Bad("pointer list offset overflow".into())
    })?)?;

    if count > MAX_VSD_POINTERS {
        return Err(VsdError::Limit("pointer list exceeds MAX_VSD_POINTERS".into()));
    }
    let entries_off = list_off
        .checked_add(8)
        .ok_or_else(|| VsdError::Bad("pointer list offset overflow".into()))?;
    let needed = count
        .checked_mul(version.ptr_size())
        .and_then(|n| entries_off.checked_add(n))
        .ok_or_else(|| VsdError::Bad("pointer list size overflow".into()))?;
    if needed > buf.len() {
        return Err(VsdError::Bad("pointer list extends past end of stream".into()));
    }

    let mut out = Vec::with_capacity(count.min(4_096));
    let psz = version.ptr_size();
    for i in 0..count {
        let p = parse_pointer(buf, entries_off + i * psz, version)?;
        out.push(p);
    }
    Ok(out)
}

// ── Bounded Visio LZSS Decompressor (+ Clean-Room Compressor for Tests) ──────

/// Decompresses a Visio 4096-byte ring-buffer LZSS stream with strict output size
/// and expansion ratio bounds. Never panics on truncated or malformed backreferences.
pub fn decompress_lzss(src: &[u8], max_out: usize) -> Result<Vec<u8>, VsdError> {
    let hard_cap = max_out.min(MAX_VSD_STREAM_BYTES);
    if src.len() > MAX_VSD_STREAM_BYTES {
        return Err(VsdError::Limit("compressed VSD stream exceeds 64 MiB limit".into()));
    }
    let mut ring = [0u8; RING_SIZE];
    let mut ring_pos = RING_INIT_POS;
    let mut out = Vec::with_capacity(src.len().min(65_536));
    let mut pos = 0usize;

    while let Some(&flags) = src.get(pos) {
        pos += 1;
        for bit in 0..8u8 {
            if pos >= src.len() {
                break;
            }
            if (flags & (1u8 << bit)) != 0 {
                let Some(&b) = src.get(pos) else { break };
                pos += 1;
                if out.len() >= hard_cap {
                    return Err(VsdError::Limit(
                        "LZSS decompressed stream exceeds 64 MiB limit".into(),
                    ));
                }
                out.push(b);
                ring[ring_pos] = b;
                ring_pos = (ring_pos + 1) & RING_MASK;
            } else {
                let Some(&b0) = src.get(pos) else { break };
                let Some(&b1) = src.get(pos + 1) else { break };
                pos += 2;
                let mut addr = (b0 as usize) | (((b1 as usize) & 0xF0) << 4);
                let len = ((b1 as usize) & 0x0F) + 3;
                if out.len().saturating_add(len) > hard_cap {
                    return Err(VsdError::Limit(
                        "LZSS decompressed stream exceeds 64 MiB limit".into(),
                    ));
                }
                for _ in 0..len {
                    let b = ring[addr];
                    addr = (addr + 1) & RING_MASK;
                    out.push(b);
                    ring[ring_pos] = b;
                    ring_pos = (ring_pos + 1) & RING_MASK;
                }
            }
            if out.len() > LZSS_RATIO_MIN_OUT
                && out.len() > src.len().saturating_mul(MAX_LZSS_RATIO)
            {
                return Err(VsdError::Limit(
                    "LZSS decompression bomb: expansion ratio exceeds limit".into(),
                ));
            }
        }
    }
    Ok(out)
}

/// Clean-room Visio 4096-byte ring-buffer LZSS encoder used by unit tests and
/// `examples/corpus_diagram.rs` to generate genuine compressed `.vsd` streams.
#[doc(hidden)]
pub fn compress_lzss(src: &[u8]) -> Vec<u8> {
    let mut ring = [0u8; RING_SIZE];
    let mut ring_pos = RING_INIT_POS;
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0usize;

    while i < src.len() {
        let flag_idx = out.len();
        out.push(0u8);
        let mut flags = 0u8;

        for bit in 0..8u8 {
            if i >= src.len() {
                break;
            }
            // Search backward up to 256 positions for a match of length 3..=18.
            let max_match = (src.len() - i).min(18);
            let mut best_len = 0usize;
            let mut best_addr = 0usize;

            if max_match >= 3 {
                let lookback = i.min(256);
                for dist in 1..=lookback {
                    let cand_addr = ring_pos.wrapping_sub(dist) & RING_MASK;
                    let mut mlen = 0usize;
                    let mut a = cand_addr;
                    while mlen < max_match && mlen < dist {
                        if ring[a] != src[i + mlen] {
                            break;
                        }
                        a = (a + 1) & RING_MASK;
                        mlen += 1;
                    }
                    if mlen >= 3 && mlen > best_len {
                        best_len = mlen;
                        best_addr = cand_addr;
                        if best_len == max_match {
                            break;
                        }
                    }
                }
            }

            if best_len >= 3 {
                let b0 = (best_addr & 0xFF) as u8;
                let b1 = (((best_addr >> 4) & 0xF0) | ((best_len - 3) & 0x0F)) as u8;
                out.push(b0);
                out.push(b1);
                for _ in 0..best_len {
                    let b = src[i];
                    i += 1;
                    ring[ring_pos] = b;
                    ring_pos = (ring_pos + 1) & RING_MASK;
                }
            } else {
                flags |= 1u8 << bit;
                let b = src[i];
                i += 1;
                out.push(b);
                ring[ring_pos] = b;
                ring_pos = (ring_pos + 1) & RING_MASK;
            }
        }
        out[flag_idx] = flags;
    }
    out
}

// ── Optional OLE2 SummaryInformation Title Reader ([MS-OLEPS]) ───────────────

const FMTID_SUMMARY_INFO: [u8; 16] = [
    0xE0, 0x85, 0x9F, 0xF2, 0xF9, 0x4F, 0x68, 0x10, 0xAB, 0x91, 0x08, 0x00, 0x2B, 0x27, 0xB3, 0xD9,
];

fn parse_summary_title(data: &[u8]) -> Option<String> {
    if data.len() < 48 {
        return None;
    }
    let byte_order = read_u16(data, 0).ok()?;
    let format = read_u16(data, 2).ok()?;
    if byte_order != 0xFFFE || format != 0 {
        return None;
    }
    let num_sections = (read_u32(data, 24).ok()? as usize).min(MAX_OLEPS_SECTIONS);
    for s in 0..num_sections {
        let entry_off = 28usize.checked_add(s.checked_mul(20)?)?;
        let fmtid = data.get(entry_off..entry_off.checked_add(16)?)?;
        if fmtid != FMTID_SUMMARY_INFO {
            continue;
        }
        let sec_off = read_u32(data, entry_off.checked_add(16)?) .ok()? as usize;
        let _sec_size = read_u32(data, sec_off).ok()?;
        let num_props = (read_u32(data, sec_off.checked_add(4)?).ok()? as usize).min(MAX_OLEPS_PROPS);
        for p in 0..num_props {
            let pid_off = sec_off.checked_add(8)?.checked_add(p.checked_mul(8)?)?;
            let prop_id = read_u32(data, pid_off).ok()?;
            let rel_off = read_u32(data, pid_off.checked_add(4)?).ok()? as usize;
            if prop_id != 2 {
                continue; // PIDSI_TITLE = 2
            }
            let val_off = sec_off.checked_add(rel_off)?;
            let vt = read_u32(data, val_off).ok()?;
            let count = read_u32(data, val_off.checked_add(4)?).ok()? as usize;
            let payload_off = val_off.checked_add(8)?;
            if vt == 0x001E {
                // VT_LPSTR
                let n = count.min(MAX_NAME_BYTES);
                let raw = data.get(payload_off..payload_off.checked_add(n)?)?;
                return Some(decode_legacy_8bit_bounded(raw, MAX_NAME_BYTES));
            } else if vt == 0x001F {
                // VT_LPWSTR
                let n = count.min(MAX_NAME_BYTES);
                let byte_len = n.checked_mul(2)?;
                let raw = data.get(payload_off..payload_off.checked_add(byte_len)?)?;
                return Some(decode_utf16le_bounded(raw, MAX_NAME_BYTES));
            }
        }
    }
    None
}

// ── Chunk Iterator ───────────────────────────────────────────────────────────

fn parse_chunks(buf: &[u8]) -> Result<Vec<Chunk<'_>>, VsdError> {
    let mut chunks = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let rem = buf.len() - pos;
        if rem < 19 {
            // Allow trailing zero padding shorter than one header; reject non-zero truncation.
            if buf[pos..].iter().all(|&b| b == 0) {
                break;
            }
            return Err(VsdError::Bad("truncated VSD chunk header".into()));
        }
        if chunks.len() >= MAX_CHUNKS_PER_STREAM {
            return Err(VsdError::Limit("chunk count exceeds per-stream limit".into()));
        }
        let chunk_type = read_u32(buf, pos)?;
        let id = read_u32(buf, pos + 4)?;
        let list = read_u32(buf, pos + 8)?;
        let data_len = read_u32(buf, pos + 12)? as usize;
        let level = read_u16(buf, pos + 16)?;
        let flags = read_u8(buf, pos + 18)?;
        let data_start = pos
            .checked_add(19)
            .ok_or_else(|| VsdError::Bad("chunk header offset overflow".into()))?;
        let data_end = data_start
            .checked_add(data_len)
            .ok_or_else(|| VsdError::Bad("chunk length overflow".into()))?;
        let data = buf
            .get(data_start..data_end)
            .ok_or_else(|| VsdError::Bad("chunk data length extends past stream end".into()))?;
        chunks.push(Chunk { chunk_type, id, _list: list, level, _flags: flags, data });
        pos = data_end;
    }
    Ok(chunks)
}

// ── VSD Reader State ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
enum ParentRef {
    Raw(u32),
    Actual(ShapeId),
}

struct ShapeBuilder {
    shape: Shape,
    parent: Option<ParentRef>,
    has_explicit_xform: bool,
    raw_text: String,
    char_runs: Vec<(usize, u32)>,
    para_runs: Vec<(usize, u32)>,
    has_spline_start: bool,
    geom_count: usize,
}

impl ShapeBuilder {
    fn new(id: ShapeId, kind: ShapeKind, parent: Option<ParentRef>) -> Self {
        let mut shape = Shape::new_rect(id, 0.0, 0.0, 1.0, 1.0);
        shape.kind = kind;
        shape.geoms.clear();
        shape.connection_points.clear();
        shape.style = ShapeStyle::default();
        ShapeBuilder {
            shape,
            parent,
            has_explicit_xform: false,
            raw_text: String::new(),
            char_runs: Vec::new(),
            para_runs: Vec::new(),
            has_spline_start: false,
            geom_count: 0,
        }
    }

    fn finalize(mut self) -> Result<Shape, VsdError> {
        // Synthesize 2D frame and default line geometry for 1D connectors lacking explicit ones.
        if let Some(line) = self.shape.line_1d {
            self.shape.is_1d = true;
            let dx = line.end_x - line.begin_x;
            let dy = line.end_y - line.begin_y;
            let len = dx.hypot(dy);
            let mid_x = line.begin_x * 0.5 + line.end_x * 0.5;
            let mid_y = line.begin_y * 0.5 + line.end_y * 0.5;
            if !dx.is_finite() || !dy.is_finite() || !len.is_finite() || !mid_x.is_finite() || !mid_y.is_finite() {
                return Err(VsdError::Bad("extreme 1D connector endpoints overflow f64".into()));
            }
            if !self.has_explicit_xform {
                let angle = dy.atan2(dx);
                let safe_len = if len > 1e-9 { len } else { 1e-6 };
                self.shape.xform = Xform2D {
                    pin_x: mid_x,
                    pin_y: mid_y,
                    loc_pin_x: safe_len * 0.5,
                    loc_pin_y: 0.0,
                    width: safe_len,
                    height: 0.0,
                    angle,
                    flip_x: false,
                    flip_y: false,
                };
            }
            if self.shape.geoms.is_empty() {
                self.shape.geoms.push(GeomSection {
                    ix: 0,
                    no_fill: true,
                    rows: vec![
                        GeomRow::MoveTo { x: 0.0, y: 0.0 },
                        GeomRow::LineTo { x: len, y: 0.0 },
                    ],
                    ..Default::default()
                });
            }
        }

        // Split raw_text cleanly along CharIX / ParaIX boundaries (never mid-UTF-8-codepoint).
        if !self.raw_text.is_empty() {
            build_text_runs(
                &self.raw_text,
                &self.char_runs,
                &self.para_runs,
                &mut self.shape.text,
            )?;
        }

        Ok(self.shape)
    }
}

struct PageBuilder {
    page: Page,
    shapes: Vec<ShapeBuilder>,
    used_ids: HashSet<ShapeId>,
    next_fallback_id: u32,
    raw_to_actual: HashMap<u32, ShapeId>,
    /// Stack of `(chunk_level, actual_group_id)` for level-based nesting.
    group_stack: Vec<(u16, ShapeId)>,
}

impl PageBuilder {
    fn new(id: PageId, name: String) -> Self {
        PageBuilder {
            page: Page::new(id, name),
            shapes: Vec::new(),
            used_ids: HashSet::new(),
            next_fallback_id: 1,
            raw_to_actual: HashMap::new(),
            group_stack: Vec::new(),
        }
    }

    fn finalize(mut self, rep: &mut Report) -> Result<Page, VsdError> {
        let mut parent_map: HashMap<ShapeId, ShapeId> = HashMap::new();
        let mut shape_order: Vec<ShapeId> = Vec::with_capacity(self.shapes.len());
        let mut finalized_shapes: Vec<Shape> = Vec::with_capacity(self.shapes.len());

        // Resolve parent links and finalize each shape.
        for sb in self.shapes {
            let sid = sb.shape.id;
            let resolved_parent = sb
                .parent
                .and_then(|pref| match pref {
                    ParentRef::Raw(pr) => self.raw_to_actual.get(&pr).copied(),
                    ParentRef::Actual(aid) => Some(aid),
                })
                .filter(|&pid| pid != sid);
            if let Some(pid) = resolved_parent {
                parent_map.insert(sid, pid);
            }
            shape_order.push(sid);
            finalized_shapes.push(sb.finalize()?);
        }

        // Strip invalid parent edges pointing to non-Group shapes in one order-independent pass,
        // then verify group nesting depth <= MAX_GROUP_DEPTH and reject parent cycles.
        let valid_groups: HashSet<ShapeId> = finalized_shapes
            .iter()
            .filter(|s| s.kind == ShapeKind::Group)
            .map(|s| s.id)
            .collect();
        parent_map.retain(|_, pid| valid_groups.contains(pid));

        for &sid in &shape_order {
            let mut cur = parent_map.get(&sid).copied();
            let mut depth = 0usize;
            let mut seen = HashSet::new();
            seen.insert(sid);
            while let Some(pid) = cur {
                depth += 1;
                if depth > MAX_GROUP_DEPTH || !seen.insert(pid) {
                    return Err(VsdError::Limit(
                        "VSD shape group nesting exceeds MAX_GROUP_DEPTH or is cyclic".into(),
                    ));
                }
                cur = parent_map.get(&pid).copied();
            }
        }

        // Attach children to parent Groups and populate `top_level`.
        let mut children_by_group: HashMap<ShapeId, Vec<ShapeId>> = HashMap::new();
        for &sid in &shape_order {
            if let Some(&pid) = parent_map.get(&sid) {
                children_by_group.entry(pid).or_default().push(sid);
            } else {
                self.page.top_level.push(sid);
            }
        }
        for sh in &mut finalized_shapes {
            if let Some(kids) = children_by_group.remove(&sh.id) {
                sh.children = kids;
            }
        }

        // Remap Connect sheet IDs if duplicate raw shape IDs were deduplicated.
        for c in &mut self.page.connects {
            if let Some(&mapped) = self.raw_to_actual.get(&c.from_sheet) {
                c.from_sheet = mapped;
            }
            if let Some(&mapped) = self.raw_to_actual.get(&c.to_sheet) {
                c.to_sheet = mapped;
            }
        }

        // Sort shapes by ID for O(log N) `Page::shape` lookups.
        finalized_shapes.sort_by_key(|s| s.id);
        self.page.shapes = finalized_shapes;
        let _ = rep;
        Ok(self.page)
    }
}

struct VsdReader {
    doc: Diagram,
    loaded: Loaded,
    version: VsdVersion,
    face_by_id: HashMap<u16, String>,
    visited_offsets: HashSet<u32>,
    pointers_visited: usize,
    total_decompressed: usize,
    media_total_bytes: usize,
}

impl VsdReader {
    fn new() -> Self {
        let mut doc = Diagram::new();
        doc.pages.clear();
        doc.next_id = 1;
        VsdReader {
            doc,
            loaded: Loaded::default(),
            version: VsdVersion::V11,
            face_by_id: HashMap::new(),
            visited_offsets: HashSet::new(),
            pointers_visited: 0,
            total_decompressed: 0,
            media_total_bytes: 0,
        }
    }

    fn scan_inert_entries(&mut self, cfb: &Cfb<'_>) {
        let mut saw_vba = false;
        let mut saw_ole = false;
        let mut saw_metafile = false;
        for entry in &cfb.entries {
            let lower_path = entry.path.to_ascii_lowercase();
            if lower_path.ends_with(".wmf") || lower_path.ends_with(".emf") {
                saw_metafile = true;
            }
            for seg in entry.path.split('/') {
                if seg.eq_ignore_ascii_case("VBA")
                    || seg.eq_ignore_ascii_case("_VBA_PROJECT_CUR")
                    || seg.eq_ignore_ascii_case("_VBA_PROJECT")
                    || seg.eq_ignore_ascii_case("VBA_PROJECT")
                {
                    saw_vba = true;
                } else if seg
                    .as_bytes()
                    .get(..3)
                    .is_some_and(|p| p.eq_ignore_ascii_case(b"MBD"))
                    || seg.eq_ignore_ascii_case("ObjectPool")
                    || seg.eq_ignore_ascii_case("Ole10Native")
                    || seg.eq_ignore_ascii_case("Embedded")
                {
                    saw_ole = true;
                }
            }
        }
        if saw_vba {
            self.loaded.report.note(
                Kind::Inert,
                "VBA macros in VSD (dropped and never executed)",
            );
        }
        if saw_ole {
            self.loaded.report.note(
                Kind::Inert,
                "embedded OLE objects in VSD (dropped and never activated)",
            );
        }
        if saw_metafile {
            self.loaded.report.note(
                Kind::Inert,
                "embedded WMF/EMF metafile in VSD (dropped; kept inert)",
            );
        }
    }

    /// Reads and optionally LZSS-decompresses a stream referenced by `ptr`, enforcing
    /// cycle detection (`visited_offsets`), `MAX_VSD_POINTERS`, bounds, and size caps.
    fn load_stream(&mut self, visio_doc: &[u8], ptr: Pointer) -> Result<Vec<u8>, VsdError> {
        if ptr.length == 0 {
            return Ok(Vec::new());
        }
        self.pointers_visited = self.pointers_visited.saturating_add(1);
        if self.pointers_visited > MAX_VSD_POINTERS {
            return Err(VsdError::Limit("VSD pointer count exceeds MAX_VSD_POINTERS".into()));
        }
        if !self.visited_offsets.insert(ptr.offset) {
            return Err(VsdError::Bad(format!(
                "cyclic or duplicate VSD pointer offset 0x{:X}",
                ptr.offset
            )));
        }
        let start = ptr.offset as usize;
        let len = ptr.length as usize;
        let end = start
            .checked_add(len)
            .ok_or_else(|| VsdError::Bad("pointer offset + length overflow".into()))?;
        let raw = visio_doc.get(start..end).ok_or_else(|| {
            VsdError::Bad(format!(
                "pointer range 0x{start:X}..0x{end:X} exceeds VisioDocument stream length {}",
                visio_doc.len()
            ))
        })?;
        let remaining = MAX_VSD_TOTAL_DECOMPRESSED.saturating_sub(self.total_decompressed);
        if ptr.is_compressed() {
            let decompressed = decompress_lzss(raw, remaining.min(MAX_VSD_STREAM_BYTES))?;
            self.total_decompressed = self.total_decompressed.saturating_add(decompressed.len());
            Ok(decompressed)
        } else {
            if raw.len() > remaining || raw.len() > MAX_VSD_STREAM_BYTES {
                return Err(VsdError::Limit("VSD streams exceed 64 MiB memory budget".into()));
            }
            self.total_decompressed = self.total_decompressed.saturating_add(raw.len());
            Ok(raw.to_vec())
        }
    }

    fn parse_document(&mut self, visio_doc: &[u8], trailer_ptr: Pointer) -> Result<(), VsdError> {
        let trailer_bytes = self.load_stream(visio_doc, trailer_ptr)?;
        if trailer_bytes.is_empty() {
            return Err(VsdError::Bad("empty VSD trailer stream".into()));
        }
        let top_ptrs = parse_pointer_list(&trailer_bytes, self.version)?;

        // Two-pass dispatch over trailer pointers so Colors, FontNames, and StyleSheets
        // are loaded before Masters and Pages reference them.
        let mut deferred_masters = Vec::new();
        let mut deferred_pages = Vec::new();

        for ptr in top_ptrs {
            if ptr.length == 0 {
                continue;
            }
            match ptr.ptr_type {
                stream_type::COLORS => self.parse_colors_stream(visio_doc, ptr)?,
                stream_type::FONT_NAMES => self.parse_fonts_stream(visio_doc, ptr)?,
                stream_type::STYLESHEETS => self.parse_stylesheets_stream(visio_doc, ptr, 1)?,
                stream_type::DOCUMENT => self.parse_doc_stream(visio_doc, ptr)?,
                stream_type::FOREIGN_DATA => {
                    let raw = self.load_stream(visio_doc, ptr)?;
                    let _ = self.handle_foreign_data_blob(&raw);
                }
                stream_type::MASTERS | stream_type::MASTER => deferred_masters.push(ptr),
                stream_type::PAGES | stream_type::PAGE => deferred_pages.push(ptr),
                other => {
                    self.loaded.report.note_at(
                        Kind::Approximate,
                        "unmodeled legacy VSD stream",
                        || format!("0x{other:04X}"),
                    );
                }
            }
        }

        self.guard_stylesheet_cycles();

        for ptr in deferred_masters {
            if ptr.ptr_type == stream_type::MASTERS && ptr.is_pointer_list() {
                self.parse_masters_list(visio_doc, ptr, 1)?;
            } else {
                self.parse_master_stream(visio_doc, ptr, 1)?;
            }
        }

        for ptr in deferred_pages {
            if ptr.ptr_type == stream_type::PAGES && ptr.is_pointer_list() {
                self.parse_pages_list(visio_doc, ptr, 1)?;
            } else {
                self.parse_page_stream(visio_doc, ptr, 1)?;
            }
        }

        self.guard_backpage_cycles();

        // Recompute `next_id` strictly above all observed IDs.
        let mut max_id = 1u32;
        for p in &self.doc.pages {
            max_id = max_id.max(p.id);
            for s in &p.shapes {
                max_id = max_id.max(s.id);
            }
        }
        for m in &self.doc.masters {
            max_id = max_id.max(m.id);
            for s in &m.shapes {
                max_id = max_id.max(s.id);
            }
        }
        self.doc.next_id = max_id.saturating_add(1);
        self.loaded.pages = self.doc.pages.len() as u64;
        self.loaded.masters = self.doc.masters.len() as u64;
        self.loaded.media = self.doc.media.len() as u64;
        Ok(())
    }

    fn parse_colors_stream(&mut self, visio_doc: &[u8], ptr: Pointer) -> Result<(), VsdError> {
        let bytes = self.load_stream(visio_doc, ptr)?;
        for ch in parse_chunks(&bytes)? {
            if ch.chunk_type == chunk_type::COLORS {
                self.parse_colors_chunk(ch.data)?;
            } else {
                self.note_unmodeled_chunk(ch.chunk_type);
            }
        }
        Ok(())
    }

    fn parse_colors_chunk(&mut self, data: &[u8]) -> Result<(), VsdError> {
        if data.len() < 4 {
            return Ok(());
        }
        let count = read_u32(data, 0)? as usize;
        if count > MAX_PALETTE {
            return Err(VsdError::Limit("Colors palette exceeds limit".into()));
        }
        let needed = count
            .checked_mul(4)
            .and_then(|n| n.checked_add(4))
            .ok_or_else(|| VsdError::Bad("Colors chunk size overflow".into()))?;
        if needed > data.len() {
            return Err(VsdError::Bad("truncated Colors chunk".into()));
        }
        if count > 0 {
            self.doc.palette.clear();
            self.doc.palette.reserve(count);
            for i in 0..count {
                let o = 4 + i * 4;
                let r = data[o] as u32;
                let g = data[o + 1] as u32;
                let b = data[o + 2] as u32;
                self.doc.palette.push((r << 16) | (g << 8) | b);
            }
        }
        Ok(())
    }

    fn parse_fonts_stream(&mut self, visio_doc: &[u8], ptr: Pointer) -> Result<(), VsdError> {
        let bytes = self.load_stream(visio_doc, ptr)?;
        self.doc.face_names.clear();
        for ch in parse_chunks(&bytes)? {
            match ch.chunk_type {
                chunk_type::FACE_NAME | chunk_type::FONT_IX => {
                    if self.doc.face_names.len() >= MAX_PALETTE {
                        return Err(VsdError::Limit("FaceNames exceeds limit".into()));
                    }
                    if ch.data.len() < 4 {
                        continue;
                    }
                    let id = read_u16(ch.data, 0)?;
                    let _charset = read_u16(ch.data, 2)?;
                    let (name, _) = read_len_str(ch.data, 4, self.version, MAX_NAME_BYTES)?;
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        let clean = truncate_str(trimmed, MAX_NAME_BYTES);
                        self.face_by_id.insert(id, clean.clone());
                        self.doc.face_names.push(clean);
                    }
                }
                other => self.note_unmodeled_chunk(other),
            }
        }
        Ok(())
    }

    fn parse_doc_stream(&mut self, visio_doc: &[u8], ptr: Pointer) -> Result<(), VsdError> {
        let bytes = self.load_stream(visio_doc, ptr)?;
        for ch in parse_chunks(&bytes)? {
            match ch.chunk_type {
                chunk_type::COLORS => self.parse_colors_chunk(ch.data)?,
                other => self.note_unmodeled_chunk(other),
            }
        }
        Ok(())
    }

    fn parse_stylesheets_stream(
        &mut self,
        visio_doc: &[u8],
        ptr: Pointer,
        depth: usize,
    ) -> Result<(), VsdError> {
        if depth > MAX_PTR_DEPTH {
            return Err(VsdError::Limit("pointer list nesting exceeds MAX_PTR_DEPTH".into()));
        }
        let bytes = self.load_stream(visio_doc, ptr)?;
        if ptr.is_pointer_list() {
            for sub in parse_pointer_list(&bytes, self.version)? {
                if sub.length == 0 {
                    continue;
                }
                self.parse_stylesheets_stream(visio_doc, sub, depth + 1)?;
            }
            return Ok(());
        }
        let mut cur: Option<StyleSheet> = None;
        for ch in parse_chunks(&bytes)? {
            match ch.chunk_type {
                chunk_type::STYLESHEET => {
                    if let Some(ss) = cur.take() {
                        self.push_stylesheet(ss)?;
                    }
                    if ch.data.len() < 12 {
                        return Err(VsdError::Bad("truncated StyleSheet chunk".into()));
                    }
                    let line_s = opt_id(read_u32(ch.data, 0)?);
                    let fill_s = opt_id(read_u32(ch.data, 4)?);
                    let text_s = opt_id(read_u32(ch.data, 8)?);
                    let (name, _) = read_len_str(ch.data, 12, self.version, MAX_NAME_BYTES)?;
                    cur = Some(StyleSheet {
                        id: ch.id,
                        name,
                        line_style: line_s,
                        fill_style: fill_s,
                        text_style: text_s,
                        style: ShapeStyle {
                            line_style: line_s,
                            fill_style: fill_s,
                            text_style: text_s,
                            ..Default::default()
                        },
                        cells: BTreeMap::new(),
                    });
                }
                chunk_type::LINE => {
                    if let Some(ss) = cur.as_mut() {
                        ss.style.stroke = Some(self.parse_line_chunk(ch.data)?);
                    }
                }
                chunk_type::FILL => {
                    if let Some(ss) = cur.as_mut() {
                        ss.style.fill = Some(self.parse_fill_chunk(ch.data)?);
                    }
                }
                other => self.note_unmodeled_chunk(other),
            }
        }
        if let Some(ss) = cur.take() {
            self.push_stylesheet(ss)?;
        }
        Ok(())
    }

    fn push_stylesheet(&mut self, ss: StyleSheet) -> Result<(), VsdError> {
        if self.doc.style_sheets.len() >= MAX_STYLESHEETS {
            return Err(VsdError::Limit("exceeds MAX_STYLESHEETS".into()));
        }
        self.doc.style_sheets.push(ss);
        Ok(())
    }

    fn guard_stylesheet_cycles(&mut self) {
        // First-wins map matching `Diagram::style_sheet(id)` (`.iter().find(...)`).
        let mut by_id: HashMap<StyleId, (Option<StyleId>, Option<StyleId>, Option<StyleId>)> =
            HashMap::new();
        for ss in &self.doc.style_sheets {
            by_id
                .entry(ss.id)
                .or_insert((ss.line_style, ss.fill_style, ss.text_style));
        }

        let mut bad_line: HashSet<usize> = HashSet::new();
        let mut bad_fill: HashSet<usize> = HashSet::new();
        let mut bad_text: HashSet<usize> = HashSet::new();

        for (idx, ss) in self.doc.style_sheets.iter().enumerate() {
            for channel in 0..3 {
                let mut cur = match channel {
                    0 => ss.line_style,
                    1 => ss.fill_style,
                    _ => ss.text_style,
                };
                let mut seen = HashSet::new();
                seen.insert(ss.id);
                let mut steps = 0usize;
                while let Some(next_id) = cur {
                    steps += 1;
                    if !seen.insert(next_id) || steps > MAX_INHERIT_DEPTH {
                        match channel {
                            0 => {
                                bad_line.insert(idx);
                            }
                            1 => {
                                bad_fill.insert(idx);
                            }
                            _ => {
                                bad_text.insert(idx);
                            }
                        }
                        break;
                    }
                    cur = by_id.get(&next_id).and_then(|t| match channel {
                        0 => t.0,
                        1 => t.1,
                        _ => t.2,
                    });
                }
            }
        }

        for (idx, ss) in self.doc.style_sheets.iter_mut().enumerate() {
            if bad_line.contains(&idx) {
                ss.line_style = None;
                ss.style.line_style = None;
                self.loaded.report.note_at(
                    Kind::Approximate,
                    "cyclic or deep StyleSheet LineStyle chain broken",
                    || format!("StyleSheet {}", ss.id),
                );
            }
            if bad_fill.contains(&idx) {
                ss.fill_style = None;
                ss.style.fill_style = None;
                self.loaded.report.note_at(
                    Kind::Approximate,
                    "cyclic or deep StyleSheet FillStyle chain broken",
                    || format!("StyleSheet {}", ss.id),
                );
            }
            if bad_text.contains(&idx) {
                ss.text_style = None;
                ss.style.text_style = None;
                self.loaded.report.note_at(
                    Kind::Approximate,
                    "cyclic or deep StyleSheet TextStyle chain broken",
                    || format!("StyleSheet {}", ss.id),
                );
            }
        }
    }

    fn parse_masters_list(
        &mut self,
        visio_doc: &[u8],
        ptr: Pointer,
        depth: usize,
    ) -> Result<(), VsdError> {
        if depth > MAX_PTR_DEPTH {
            return Err(VsdError::Limit("pointer list nesting exceeds MAX_PTR_DEPTH".into()));
        }
        let bytes = self.load_stream(visio_doc, ptr)?;
        for sub in parse_pointer_list(&bytes, self.version)? {
            if sub.length == 0 {
                continue;
            }
            self.parse_master_stream(visio_doc, sub, depth + 1)?;
        }
        Ok(())
    }

    fn parse_master_stream(
        &mut self,
        visio_doc: &[u8],
        ptr: Pointer,
        depth: usize,
    ) -> Result<(), VsdError> {
        if depth > MAX_PTR_DEPTH {
            return Err(VsdError::Limit("pointer list nesting exceeds MAX_PTR_DEPTH".into()));
        }
        if self.doc.masters.len() >= MAX_MASTERS {
            return Err(VsdError::Limit("exceeds MAX_MASTERS".into()));
        }
        let bytes = self.load_stream(visio_doc, ptr)?;
        let fallback_id = (self.doc.masters.len() as u32) + 1;
        let mut pb = PageBuilder::new(fallback_id, format!("Master-{fallback_id}"));
        let mut master_id = fallback_id;
        let mut master_name = format!("Master-{fallback_id}");
        let mut prompt = String::new();
        let mut unique_id = String::new();
        let mut master_type = MasterType::Normal;

        if ptr.is_pointer_list() {
            for sub in parse_pointer_list(&bytes, self.version)? {
                if sub.length == 0 {
                    continue;
                }
                let sub_bytes = self.load_stream(visio_doc, sub)?;
                self.apply_master_chunks(
                    &sub_bytes,
                    &mut master_id,
                    &mut master_name,
                    &mut prompt,
                    &mut unique_id,
                    &mut master_type,
                    &mut pb,
                )?;
            }
        } else {
            self.apply_master_chunks(
                &bytes,
                &mut master_id,
                &mut master_name,
                &mut prompt,
                &mut unique_id,
                &mut master_type,
                &mut pb,
            )?;
        }

        let finalized = pb.finalize(&mut self.loaded.report)?;
        self.doc.masters.push(Master {
            id: master_id,
            name: master_name,
            prompt,
            unique_id,
            master_type,
            shapes: finalized.shapes,
            root_shapes: finalized.top_level,
            icon_png: None,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_master_chunks(
        &mut self,
        bytes: &[u8],
        master_id: &mut MasterId,
        master_name: &mut String,
        prompt: &mut String,
        unique_id: &mut String,
        master_type: &mut MasterType,
        pb: &mut PageBuilder,
    ) -> Result<(), VsdError> {
        for ch in parse_chunks(bytes)? {
            if ch.chunk_type == chunk_type::MASTER {
                if ch.id != NO_ID && ch.id != 0 {
                    *master_id = ch.id;
                }
                if !ch.data.is_empty() {
                    let mt = read_u8(ch.data, 0)?;
                    *master_type = match mt {
                        2 => MasterType::DataGraphic,
                        3 => MasterType::Theme,
                        _ => MasterType::Normal,
                    };
                    let (n, next) = read_len_str(ch.data, 1, self.version, MAX_NAME_BYTES)?;
                    if !n.is_empty() {
                        *master_name = n;
                    }
                    let (u, next2) = read_len_str(ch.data, next, self.version, MAX_NAME_BYTES)?;
                    if !u.is_empty() {
                        *unique_id = u;
                    }
                    let (p, _) = read_len_str(ch.data, next2, self.version, MAX_NAME_BYTES)?;
                    if !p.is_empty() {
                        *prompt = p;
                    }
                }
            } else {
                self.apply_page_chunk(ch, pb, MAX_MASTERS)?;
            }
        }
        Ok(())
    }

    fn parse_pages_list(
        &mut self,
        visio_doc: &[u8],
        ptr: Pointer,
        depth: usize,
    ) -> Result<(), VsdError> {
        if depth > MAX_PTR_DEPTH {
            return Err(VsdError::Limit("pointer list nesting exceeds MAX_PTR_DEPTH".into()));
        }
        let bytes = self.load_stream(visio_doc, ptr)?;
        for sub in parse_pointer_list(&bytes, self.version)? {
            if sub.length == 0 {
                continue;
            }
            self.parse_page_stream(visio_doc, sub, depth + 1)?;
        }
        Ok(())
    }

    fn parse_page_stream(
        &mut self,
        visio_doc: &[u8],
        ptr: Pointer,
        depth: usize,
    ) -> Result<(), VsdError> {
        if depth > MAX_PTR_DEPTH {
            return Err(VsdError::Limit("pointer list nesting exceeds MAX_PTR_DEPTH".into()));
        }
        if self.doc.pages.len() >= MAX_PAGES {
            return Err(VsdError::Limit("exceeds MAX_PAGES".into()));
        }
        let bytes = self.load_stream(visio_doc, ptr)?;
        let default_id = (self.doc.pages.len() as u32) + 1;
        let mut pb = PageBuilder::new(default_id, format!("Page-{default_id}"));

        if ptr.is_pointer_list() {
            for sub in parse_pointer_list(&bytes, self.version)? {
                if sub.length == 0 {
                    continue;
                }
                let sub_bytes = self.load_stream(visio_doc, sub)?;
                for ch in parse_chunks(&sub_bytes)? {
                    self.apply_page_chunk(ch, &mut pb, MAX_SHAPES_PER_PAGE)?;
                }
            }
        } else {
            for ch in parse_chunks(&bytes)? {
                self.apply_page_chunk(ch, &mut pb, MAX_SHAPES_PER_PAGE)?;
            }
        }

        let page = pb.finalize(&mut self.loaded.report)?;
        self.loaded.shapes = self.loaded.shapes.saturating_add(page.shapes.len() as u64);
        self.doc.pages.push(page);
        Ok(())
    }

    fn apply_page_chunk(
        &mut self,
        ch: Chunk<'_>,
        pb: &mut PageBuilder,
        max_shapes: usize,
    ) -> Result<(), VsdError> {
        match ch.chunk_type {
            chunk_type::PAGE => {
                if ch.id != NO_ID && ch.id != 0 {
                    pb.page.id = ch.id;
                }
                if ch.data.len() >= 5 {
                    pb.page.is_background = read_u8(ch.data, 0)? != 0;
                    pb.page.back_page = opt_id(read_u32(ch.data, 1)?);
                    let (name, _) = read_len_str(ch.data, 5, self.version, MAX_NAME_BYTES)?;
                    if !name.is_empty() {
                        pb.page.name = name;
                    }
                }
            }
            chunk_type::PAGE_PROPS => {
                if ch.data.len() < 16 {
                    return Err(VsdError::Bad("truncated PageProps chunk".into()));
                }
                let w = read_f64(ch.data, 0)?;
                let h = read_f64(ch.data, 8)?;
                if w > 0.0 {
                    pb.page.width_in = w;
                }
                if h > 0.0 {
                    pb.page.height_in = h;
                }
                if ch.data.len() >= 32 {
                    let ps = read_f64(ch.data, 16)?;
                    let ds = read_f64(ch.data, 24)?;
                    if ps > 0.0 {
                        pb.page.page_scale = ps;
                    }
                    if ds > 0.0 {
                        pb.page.drawing_scale = ds;
                    }
                }
            }
            chunk_type::PAGE_LAYOUT => {
                if ch.data.len() >= 4 {
                    pb.page.routing.route_style = ch.data[0];
                    pb.page.routing.route_ext = ch.data[1];
                    pb.page.routing.line_jump_code = ch.data[2];
                    pb.page.routing.line_jump_style = ch.data[3];
                }
            }
            chunk_type::LAYER_LIST
            | chunk_type::CONNECT_LIST
            | chunk_type::PROP_LIST
            | chunk_type::CHAR_LIST
            | chunk_type::PARA_LIST => {
                // Structural container headers; following chunks carry the rows.
            }
            chunk_type::LAYER => {
                if pb.page.layers.len() >= MAX_LAYERS {
                    return Err(VsdError::Limit("exceeds MAX_LAYERS".into()));
                }
                if ch.data.len() < 6 {
                    return Err(VsdError::Bad("truncated Layer chunk".into()));
                }
                let color_idx = ch.data[0];
                let r = ch.data[1];
                let g = ch.data[2];
                let b = ch.data[3];
                let flags = ch.data[4];
                let _reserved = ch.data[5];
                let (name, _) = read_len_str(ch.data, 6, self.version, MAX_NAME_BYTES)?;
                let color = if color_idx == 0xFF {
                    Some(((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
                } else if color_idx == 0xFE {
                    None
                } else {
                    self.doc.palette.get(color_idx as usize).copied()
                };
                let lid = if ch.id == NO_ID { pb.page.layers.len() as u32 } else { ch.id };
                pb.page.layers.push(Layer {
                    id: lid,
                    name: if name.is_empty() { format!("Layer-{lid}") } else { name },
                    color,
                    visible: (flags & 0x01) != 0,
                    print: (flags & 0x02) != 0,
                    active: (flags & 0x04) != 0,
                    lock: (flags & 0x08) != 0,
                    snap: (flags & 0x10) != 0,
                    glue: (flags & 0x20) != 0,
                });
            }
            chunk_type::SHAPE | chunk_type::GROUP | chunk_type::GUIDE | chunk_type::FOREIGN => {
                if pb.shapes.len() >= max_shapes {
                    return Err(VsdError::Limit("exceeds MAX_SHAPES_PER_PAGE".into()));
                }
                let kind = match ch.chunk_type {
                    chunk_type::GROUP => ShapeKind::Group,
                    chunk_type::GUIDE => ShapeKind::Guide,
                    chunk_type::FOREIGN => ShapeKind::Foreign { media: None },
                    _ => ShapeKind::Shape,
                };
                let raw_id = if ch.id == 0 || ch.id == NO_ID {
                    pb.next_fallback_id
                } else {
                    ch.id
                };
                let sid = alloc_unique_shape_id(raw_id, &mut pb.used_ids, &mut pb.next_fallback_id);
                pb.raw_to_actual.entry(raw_id).or_insert(sid);

                // Maintain level-based group stack.
                while pb.group_stack.last().is_some_and(|&(lvl, _)| ch.level <= lvl) {
                    pb.group_stack.pop();
                }

                let mut parent_raw_id = None;
                let mut master_id = None;
                let mut master_shape_id = None;
                let mut line_style = None;
                let mut fill_style = None;
                let mut text_style = None;
                let mut name = format!("Shape.{sid}");

                if ch.data.len() >= 24 {
                    parent_raw_id = opt_id(read_u32(ch.data, 0)?);
                    master_id = opt_id(read_u32(ch.data, 4)?);
                    master_shape_id = opt_id(read_u32(ch.data, 8)?);
                    line_style = opt_id(read_u32(ch.data, 12)?);
                    fill_style = opt_id(read_u32(ch.data, 16)?);
                    text_style = opt_id(read_u32(ch.data, 20)?);
                    let (parsed_name, _) = read_len_str(ch.data, 24, self.version, MAX_NAME_BYTES)?;
                    if !parsed_name.is_empty() {
                        name = parsed_name;
                    }
                }

                // Fall back to enclosing group from chunk nesting level when parent_raw_id is omitted.
                let parent_ref = match parent_raw_id {
                    Some(pr) => Some(ParentRef::Raw(pr)),
                    None => pb
                        .group_stack
                        .last()
                        .map(|&(_, enclosing_gid)| ParentRef::Actual(enclosing_gid)),
                };

                let mut sb = ShapeBuilder::new(sid, kind.clone(), parent_ref);
                sb.shape.name = name;
                sb.shape.master_id = master_id;
                sb.shape.master_shape_id = master_shape_id;
                sb.shape.style.line_style = line_style;
                sb.shape.style.fill_style = fill_style;
                sb.shape.style.text_style = text_style;

                if kind == ShapeKind::Group {
                    if pb.group_stack.len() >= MAX_GROUP_DEPTH {
                        return Err(VsdError::Limit("exceeds MAX_GROUP_DEPTH".into()));
                    }
                    pb.group_stack.push((ch.level, sid));
                }
                pb.shapes.push(sb);
            }
            chunk_type::XFORM => {
                if let Some(sb) = pb.shapes.last_mut() {
                    if ch.data.len() < 58 {
                        return Err(VsdError::Bad("truncated XForm chunk".into()));
                    }
                    let pin_x = read_f64(ch.data, 0)?;
                    let pin_y = read_f64(ch.data, 8)?;
                    let width = read_f64(ch.data, 16)?;
                    let height = read_f64(ch.data, 24)?;
                    let loc_pin_x = read_f64(ch.data, 32)?;
                    let loc_pin_y = read_f64(ch.data, 40)?;
                    let angle = read_f64(ch.data, 48)?;
                    let flip_x = ch.data[56] != 0;
                    let flip_y = ch.data[57] != 0;
                    sb.shape.xform = Xform2D {
                        pin_x,
                        pin_y,
                        loc_pin_x,
                        loc_pin_y,
                        width,
                        height,
                        angle,
                        flip_x,
                        flip_y,
                    };
                    sb.has_explicit_xform = true;
                }
            }
            chunk_type::XFORM_1D => {
                if let Some(sb) = pb.shapes.last_mut() {
                    if ch.data.len() < 32 {
                        return Err(VsdError::Bad("truncated XForm1D chunk".into()));
                    }
                    let begin_x = read_f64(ch.data, 0)?;
                    let begin_y = read_f64(ch.data, 8)?;
                    let end_x = read_f64(ch.data, 16)?;
                    let end_y = read_f64(ch.data, 24)?;
                    let mut line = sb.shape.line_1d.unwrap_or_default();
                    line.begin_x = begin_x;
                    line.begin_y = begin_y;
                    line.end_x = end_x;
                    line.end_y = end_y;
                    sb.shape.line_1d = Some(line);
                    sb.shape.is_1d = true;
                }
            }
            chunk_type::MISC => {
                if let Some(sb) = pb.shapes.last_mut() {
                    if !ch.data.is_empty() {
                        let obj_type = ch.data[0];
                        if let Some(line) = sb.shape.line_1d.as_mut() {
                            line.obj_type = obj_type;
                        }
                    }
                }
            }
            chunk_type::LINE => {
                if let Some(sb) = pb.shapes.last_mut() {
                    sb.shape.style.stroke = Some(self.parse_line_chunk(ch.data)?);
                }
            }
            chunk_type::FILL => {
                if let Some(sb) = pb.shapes.last_mut() {
                    sb.shape.style.fill = Some(self.parse_fill_chunk(ch.data)?);
                }
            }
            chunk_type::TEXT_BLOCK => {
                if let Some(sb) = pb.shapes.last_mut() {
                    if ch.data.len() >= 33 {
                        let ml = read_f64(ch.data, 0)?;
                        let mt = read_f64(ch.data, 8)?;
                        let mr = read_f64(ch.data, 16)?;
                        let mb = read_f64(ch.data, 24)?;
                        sb.shape.style.text_margin_in = Some([ml, mt, mr, mb]);
                        sb.shape.style.v_align = VAlign::from_u8(ch.data[32]);
                    }
                }
            }
            chunk_type::TEXT_XFORM => {
                if let Some(sb) = pb.shapes.last_mut() {
                    if ch.data.len() < 56 {
                        return Err(VsdError::Bad("truncated TextXForm chunk".into()));
                    }
                    sb.shape.text.xform = Some(TextTransform {
                        pin_x: read_f64(ch.data, 0)?,
                        pin_y: read_f64(ch.data, 8)?,
                        width: read_f64(ch.data, 16)?,
                        height: read_f64(ch.data, 24)?,
                        loc_pin_x: read_f64(ch.data, 32)?,
                        loc_pin_y: read_f64(ch.data, 40)?,
                        angle: read_f64(ch.data, 48)?,
                    });
                }
            }
            chunk_type::LAYER_MEM => {
                if let Some(sb) = pb.shapes.last_mut() {
                    let (s, _) = read_len_str(ch.data, 0, self.version, MAX_NAME_BYTES)?;
                    for tok in s.split(';') {
                        if let Ok(lid) = tok.trim().parse::<u32>() {
                            if sb.shape.layer_members.len() < MAX_LAYERS
                                && !sb.shape.layer_members.contains(&lid)
                            {
                                sb.shape.layer_members.push(lid);
                            }
                        }
                    }
                }
            }
            chunk_type::CONNECTION => {
                if let Some(sb) = pb.shapes.last_mut() {
                    if ch.data.len() < 33 {
                        return Err(VsdError::Bad("truncated Connection chunk".into()));
                    }
                    if sb.shape.connection_points.len() >= 1_024 {
                        return Err(VsdError::Limit("exceeds Connection point limit".into()));
                    }
                    let ix = if ch.id == NO_ID {
                        sb.shape.connection_points.len() as u32
                    } else {
                        ch.id
                    };
                    sb.shape.connection_points.push(ConnectionPoint {
                        ix: Some(ix),
                        name: None,
                        x: read_f64(ch.data, 0)?,
                        y: read_f64(ch.data, 8)?,
                        dir_x: read_f64(ch.data, 16)?,
                        dir_y: read_f64(ch.data, 24)?,
                        kind: ch.data[32].min(2),
                        del: false,
                    });
                }
            }
            chunk_type::PROP => {
                if let Some(sb) = pb.shapes.last_mut() {
                    if sb.shape.properties.len() >= MAX_PROPS_PER_SHAPE {
                        return Err(VsdError::Limit("exceeds MAX_PROPS_PER_SHAPE".into()));
                    }
                    if ch.data.len() < 3 {
                        return Err(VsdError::Bad("truncated Prop chunk".into()));
                    }
                    let prop_type = PropType::from_u8(ch.data[0]).unwrap_or(PropType::String);
                    let invisible = ch.data[1] != 0;
                    let ask = ch.data[2] != 0;
                    let (name, o1) = read_len_str(ch.data, 3, self.version, MAX_NAME_BYTES)?;
                    let (label, o2) = read_len_str(ch.data, o1, self.version, MAX_NAME_BYTES)?;
                    let (value, o3) = read_len_str(ch.data, o2, self.version, MAX_NAME_BYTES)?;
                    let (format, o4) = read_len_str(ch.data, o3, self.version, MAX_NAME_BYTES)?;
                    let (prompt, _) = read_len_str(ch.data, o4, self.version, MAX_NAME_BYTES)?;
                    let fallback = format!("Prop_{}", sb.shape.properties.len() + 1);
                    sb.shape.properties.push(ShapeProperty {
                        name: if name.is_empty() { fallback } else { name },
                        label,
                        prompt,
                        prop_type,
                        format,
                        value,
                        sort_key: String::new(),
                        invisible,
                        ask,
                    });
                }
            }
            chunk_type::TEXT => {
                if let Some(sb) = pb.shapes.last_mut() {
                    self.parse_text_chunk(ch.data, sb)?;
                }
            }
            chunk_type::FOREIGN_DATA => {
                let media_id = self.handle_foreign_data_blob(ch.data);
                if let Some(sb) = pb.shapes.last_mut() {
                    sb.shape.kind = ShapeKind::Foreign { media: media_id };
                }
            }
            chunk_type::CHAR_IX => {
                if let Some(sb) = pb.shapes.last_mut() {
                    self.parse_char_ix_chunk(ch.id, ch.data, sb)?;
                }
            }
            chunk_type::PARA_IX => {
                if let Some(sb) = pb.shapes.last_mut() {
                    self.parse_para_ix_chunk(ch.id, ch.data, sb)?;
                }
            }
            chunk_type::GEOM => {
                if let Some(sb) = pb.shapes.last_mut() {
                    if sb.shape.geoms.len() >= MAX_GEOM_SECTIONS {
                        return Err(VsdError::Limit("exceeds MAX_GEOM_SECTIONS".into()));
                    }
                    let flags = ch.data.first().copied().unwrap_or(0);
                    let ix = if ch.id == NO_ID { sb.geom_count as u32 } else { ch.id };
                    sb.geom_count += 1;
                    sb.has_spline_start = false;
                    sb.shape.geoms.push(GeomSection {
                        ix,
                        no_fill: (flags & 0x01) != 0,
                        no_line: (flags & 0x02) != 0,
                        no_show: (flags & 0x04) != 0,
                        no_snap: (flags & 0x08) != 0,
                        no_quick_drag: (flags & 0x10) != 0,
                        del: false,
                        rows: Vec::new(),
                    });
                }
            }
            chunk_type::MOVE_TO
            | chunk_type::LINE_TO
            | chunk_type::REL_MOVE_TO
            | chunk_type::REL_LINE_TO
            | chunk_type::ARC_TO
            | chunk_type::INFINITE_LINE
            | chunk_type::ELLIPSE
            | chunk_type::ELLIPTICAL_ARC_TO
            | chunk_type::REL_ELLIPTICAL_ARC_TO
            | chunk_type::REL_CUB_BEZ_TO
            | chunk_type::REL_QUAD_BEZ_TO
            | chunk_type::POLYLINE_TO
            | chunk_type::NURBS_TO
            | chunk_type::SPLINE_START
            | chunk_type::SPLINE_KNOT => {
                if let Some(sb) = pb.shapes.last_mut() {
                    self.parse_geom_row_chunk(ch.chunk_type, ch.data, sb)?;
                }
            }
            chunk_type::CONNECT => {
                if pb.page.connects.len() >= MAX_CONNECTS {
                    return Err(VsdError::Limit("exceeds MAX_CONNECTS".into()));
                }
                if ch.data.len() < 16 {
                    return Err(VsdError::Bad("truncated Connect chunk".into()));
                }
                let from_sheet = read_u32(ch.data, 0)?;
                let from_part = read_i32(ch.data, 4)?;
                let to_sheet = read_u32(ch.data, 8)?;
                let to_part = read_i32(ch.data, 12)?;
                let (from_cell, o1) = read_len_str(ch.data, 16, self.version, MAX_NAME_BYTES)?;
                let (to_cell, _) = read_len_str(ch.data, o1, self.version, MAX_NAME_BYTES)?;
                let from_cell = if from_cell.is_empty() {
                    match from_part {
                        FROM_PART_BEGIN => "BeginX".into(),
                        FROM_PART_END => "EndX".into(),
                        _ => String::new(),
                    }
                } else {
                    from_cell
                };
                let to_cell = if to_cell.is_empty() {
                    if to_part == TO_PART_WHOLE_SHAPE {
                        "PinX".into()
                    } else if to_part >= TO_PART_CONNECTION_BASE {
                        format!("Connections.X{}", to_part - TO_PART_CONNECTION_BASE + 1)
                    } else {
                        String::new()
                    }
                } else {
                    to_cell
                };
                pb.page.connects.push(Connect {
                    from_sheet,
                    from_cell,
                    from_part,
                    to_sheet,
                    to_cell,
                    to_part,
                });
            }
            other => self.note_unmodeled_chunk(other),
        }
        Ok(())
    }

    fn resolve_binary_color(&self, color_idx: u8, r: u8, g: u8, b: u8, trans: u8) -> Color {
        let alpha = 255u8.saturating_sub(trans);
        if color_idx == 0xFF {
            Color::Rgba(rgba(r, g, b, alpha))
        } else if (color_idx as usize) < self.doc.palette.len() {
            if alpha == 0xFF {
                Color::PaletteIndex(color_idx as u16)
            } else {
                let rgb24 = self.doc.palette[color_idx as usize];
                Color::Rgba((rgb24 << 8) | (alpha as u32))
            }
        } else {
            Color::Rgba(rgba(r, g, b, alpha))
        }
    }

    fn parse_line_chunk(&self, data: &[u8]) -> Result<Stroke, VsdError> {
        if data.len() < 27 {
            return Err(VsdError::Bad("truncated Line chunk".into()));
        }
        let weight_in = read_f64(data, 0)?;
        let color_idx = data[8];
        let r = data[9];
        let g = data[10];
        let b = data[11];
        let trans = data[12];
        let pattern = data[13];
        let rounding_in = read_f64(data, 14)?;
        let begin_arrow = data[22].min(45);
        let end_arrow = data[23].min(45);
        let begin_arrow_size = data[24].min(6);
        let end_arrow_size = data[25].min(6);
        let cap = match data[26] {
            0 => LineCap::Round,
            1 => LineCap::Square,
            _ => LineCap::Butt,
        };
        let color = if pattern == 0 {
            None
        } else {
            Some(self.resolve_binary_color(color_idx, r, g, b, trans))
        };
        let dash = match pattern {
            0 | 1 => DashPattern::Solid,
            2 => DashPattern::Dash,
            3 => DashPattern::Dot,
            4 => DashPattern::DashDot,
            5 => DashPattern::DashDotDot,
            9 | 10 | 16 => DashPattern::LongDash,
            _ => DashPattern::Dash,
        };
        let raw_w = weight_in * PT_PER_IN;
        let width_pt = if weight_in >= 0.0 && raw_w.is_finite() {
            raw_w.clamp(0.0, 10_000.0)
        } else {
            0.75
        };
        Ok(Stroke {
            color,
            width_pt,
            cap,
            join: LineJoin::Miter,
            miter_limit: 4.0,
            dash,
            begin_arrow,
            end_arrow,
            begin_arrow_size,
            end_arrow_size,
            rounding_in: rounding_in.max(0.0),
        })
    }

    fn parse_fill_chunk(&self, data: &[u8]) -> Result<Fill, VsdError> {
        if data.len() < 11 {
            return Err(VsdError::Bad("truncated Fill chunk".into()));
        }
        let fg = self.resolve_binary_color(data[0], data[1], data[2], data[3], data[4]);
        let bg = self.resolve_binary_color(data[5], data[6], data[7], data[8], data[9]);
        let pattern = data[10];
        let fill = match pattern {
            0 => Fill::None,
            1 => Fill::Solid(fg),
            2..=24 => {
                let hp = match pattern {
                    2 => HatchPattern::Horizontal,
                    3 => HatchPattern::Vertical,
                    4 => HatchPattern::Diag45,
                    5 => HatchPattern::Diag135,
                    6 => HatchPattern::Cross,
                    7 => HatchPattern::CrossDiag,
                    _ => HatchPattern::Diag45,
                };
                Fill::Hatch { pattern: hp, fg, bg: Some(bg), spacing_in: 0.1 }
            }
            25..=35 => {
                let angle_deg = match pattern {
                    25 | 26 | 27 => 0.0,
                    28 | 29 | 30 => 90.0,
                    31 | 32 => 45.0,
                    _ => 135.0,
                };
                Fill::Linear {
                    stops: vec![
                        GradientStop { pos: 0.0, color: bg },
                        GradientStop { pos: 1.0, color: fg },
                    ],
                    angle_deg,
                }
            }
            36..=40 => Fill::Radial {
                stops: vec![
                    GradientStop { pos: 0.0, color: bg },
                    GradientStop { pos: 1.0, color: fg },
                ],
                cx: 0.5,
                cy: 0.5,
                radius: 0.5,
            },
            _ => Fill::Solid(fg),
        };
        Ok(fill)
    }

    /// Neutralizes embedded WMF/EMF metafiles and OLE payloads in binary `.vsd`
    /// `ForeignData` chunks/streams with `Kind::Inert` (never mis-decoded as PNG/JPEG
    /// or stored raw in `doc.media`), while allowing explicitly sniffed raster images
    /// through `raster::normalize` within media caps.
    fn handle_foreign_data_blob(&mut self, data: &[u8]) -> Option<MediaId> {
        if data.is_empty() {
            return None;
        }
        // Check explicit Visio 4-byte ForeignData header `(foreign_type: u16, format: u16)`
        // alongside raw magic bytes at offsets 0, 4, and 16.
        let (hdr_type, hdr_fmt) = if data.len() >= 4 {
            (
                Some(u16::from_le_bytes([data[0], data[1]])),
                Some(u16::from_le_bytes([data[2], data[3]])),
            )
        } else {
            (None, None)
        };
        let candidates: [&[u8]; 3] = [
            data,
            data.get(4..).unwrap_or(&[]),
            data.get(16..).unwrap_or(&[]),
        ];

        // 1. Explicitly neutralize WMF/EMF before any raster decoder sees the bytes.
        let any_safe_raster = candidates.iter().any(|b| is_safe_raster_magic(b));
        let magic_metafile = candidates.iter().any(|b| is_wmf_bytes(b) || is_emf_bytes(b));
        let header_metafile = (!is_safe_raster_magic(data) && matches!(hdr_type, Some(0) | Some(4)))
            || (!any_safe_raster && matches!(hdr_fmt, Some(5) | Some(6)));
        if magic_metafile || header_metafile {
            self.loaded.report.note(
                Kind::Inert,
                "embedded WMF/EMF metafile in VSD (dropped; kept inert)",
            );
            return None;
        }

        // 2. Neutralize embedded OLE2 objects.
        let magic_ole = candidates.iter().any(|b| is_ole_bytes(b));
        if magic_ole || (!is_safe_raster_magic(data) && hdr_type == Some(2)) {
            self.loaded.report.note(
                Kind::Inert,
                "embedded OLE object in VSD ForeignData (dropped; never activated)",
            );
            return None;
        }

        // 3. Only pass explicitly sniffed safe raster bytes (PNG/JPEG/GIF/BMP/WebP/TIFF) to `raster::normalize`.
        let raster_slice = candidates.into_iter().find(|b| is_safe_raster_magic(b));
        let Some(raw_img) = raster_slice else {
            self.loaded.report.note(
                Kind::Inert,
                "unsupported binary ForeignData blob in VSD (dropped; kept inert)",
            );
            return None;
        };

        if raw_img.len() > MAX_MEDIA_BYTES
            || self.doc.media.len() >= MAX_MEDIA_ITEMS
            || self.media_total_bytes.saturating_add(raw_img.len()) > MAX_MEDIA_TOTAL
        {
            self.loaded.report.note(
                Kind::Dropped,
                "embedded VSD ForeignData image exceeds media budget",
            );
            return None;
        }
        let Some((bytes, w, h)) = raster::normalize(raw_img.to_vec()) else {
            self.loaded.report.note(
                Kind::Dropped,
                "corrupt or undecodable embedded VSD ForeignData image",
            );
            return None;
        };
        if bytes.len() > MAX_MEDIA_BYTES
            || self.media_total_bytes.saturating_add(bytes.len()) > MAX_MEDIA_TOTAL
        {
            self.loaded.report.note(
                Kind::Dropped,
                "normalized VSD ForeignData image exceeds media budget",
            );
            return None;
        }
        let mime = truncate_str(sniff_mime(&bytes, None), MAX_NAME_BYTES);
        self.media_total_bytes = self.media_total_bytes.saturating_add(bytes.len());
        let id = (self.doc.media.len() as u32) + 1;
        self.doc.media.push(MediaItem {
            id,
            mime,
            bytes,
            natural_w: w,
            natural_h: h,
        });
        Some(id)
    }

    fn parse_text_chunk(&self, data: &[u8], sb: &mut ShapeBuilder) -> Result<(), VsdError> {
        if data.len() < 8 {
            return Err(VsdError::Bad("truncated Text chunk".into()));
        }
        let declared_units = read_u32(data, 0)? as usize;
        let encoding_hint = read_u32(data, 4)?;
        let raw = &data[8..];

        let is_utf16 = match encoding_hint {
            1 | 3 => false, // explicit UTF-8 (1) or explicit Windows-1252 (3)
            2 => true,      // explicit UTF-16LE
            _ => self.version.is_utf16(),
        };

        let decoded = if is_utf16 {
            let max_raw = (MAX_TEXT_PER_SHAPE.saturating_add(4)).saturating_mul(2);
            let slice_len = if declared_units > 0 {
                declared_units.saturating_mul(2).min(raw.len())
            } else {
                raw.len()
            };
            if slice_len > max_raw {
                return Err(VsdError::Limit("exceeds MAX_TEXT_PER_SHAPE".into()));
            }
            let slice = &raw[..slice_len];
            let mut out = String::new();
            for ch in char::decode_utf16(
                slice
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]])),
            ) {
                let c = ch.unwrap_or('\u{FFFD}');
                if c == '\0' {
                    break;
                }
                if sb.raw_text.len().saturating_add(out.len()).saturating_add(c.len_utf8())
                    > MAX_TEXT_PER_SHAPE
                {
                    return Err(VsdError::Limit("exceeds MAX_TEXT_PER_SHAPE".into()));
                }
                out.push(c);
            }
            out
        } else {
            let slice_len = if declared_units > 0 {
                declared_units.min(raw.len())
            } else {
                raw.len()
            };
            let slice = &raw[..slice_len];
            let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
            let slice = &slice[..end];
            if slice.len() > MAX_TEXT_PER_SHAPE {
                return Err(VsdError::Limit("exceeds MAX_TEXT_PER_SHAPE".into()));
            }
            let out = if encoding_hint != 3 {
                if let Ok(s) = std::str::from_utf8(slice) {
                    s.to_string()
                } else {
                    decode_cp1252_checked(slice, sb.raw_text.len())?
                }
            } else {
                decode_cp1252_checked(slice, sb.raw_text.len())?
            };
            if sb.raw_text.len().saturating_add(out.len()) > MAX_TEXT_PER_SHAPE {
                return Err(VsdError::Limit("exceeds MAX_TEXT_PER_SHAPE".into()));
            }
            out
        };

        sb.raw_text.push_str(&decoded);
        Ok(())
    }

    fn parse_char_ix_chunk(
        &self,
        chunk_id: u32,
        data: &[u8],
        sb: &mut ShapeBuilder,
    ) -> Result<(), VsdError> {
        if data.len() < 20 {
            return Err(VsdError::Bad("truncated CharIX chunk".into()));
        }
        if sb.shape.text.char_styles.len() >= 1_024 {
            return Err(VsdError::Limit("CharIX count exceeds 1024 limit".into()));
        }
        let char_count = read_u32(data, 0)? as usize;
        let font_id = read_u16(data, 4)?;
        let color_idx = data[6];
        let r = data[7];
        let g = data[8];
        let b = data[9];
        let trans = data[10];
        let style_bits = data[11];
        let size_in = read_f64(data, 12)?;
        let ix = if chunk_id == NO_ID {
            sb.shape.text.char_styles.len() as u32
        } else {
            chunk_id
        };
        let font = self
            .face_by_id
            .get(&font_id)
            .cloned()
            .unwrap_or_else(|| "IBM Plex Sans".into());
        let raw_size = size_in * PT_PER_IN;
        let size_pt = if size_in > 0.0 && raw_size.is_finite() {
            raw_size.clamp(1.0, 1_000.0)
        } else {
            10.0
        };
        let color = self.resolve_binary_color(color_idx, r, g, b, trans);

        sb.shape.text.char_styles.push(CharStyle {
            ix,
            font,
            size_pt,
            color,
            bold: (style_bits & 0x01) != 0,
            italic: (style_bits & 0x02) != 0,
            underline: (style_bits & 0x04) != 0,
            strike: (style_bits & 0x08) != 0,
        });
        sb.char_runs.push((char_count, ix));
        Ok(())
    }

    fn parse_para_ix_chunk(
        &self,
        chunk_id: u32,
        data: &[u8],
        sb: &mut ShapeBuilder,
    ) -> Result<(), VsdError> {
        if data.len() < 53 {
            return Err(VsdError::Bad("truncated ParaIX chunk".into()));
        }
        if sb.shape.text.para_styles.len() >= 1_024 {
            return Err(VsdError::Limit("ParaIX count exceeds 1024 limit".into()));
        }
        let char_count = read_u32(data, 0)? as usize;
        let indent_first_in = read_f64(data, 4)?;
        let indent_left_in = read_f64(data, 12)?;
        let indent_right_in = read_f64(data, 20)?;
        let space_before_in = read_f64(data, 28)?;
        let space_after_in = read_f64(data, 36)?;
        let line_spacing = read_f64(data, 44)?;
        let align = HAlign::from_u8(data[52]).unwrap_or(HAlign::Center);
        let ix = if chunk_id == NO_ID {
            sb.shape.text.para_styles.len() as u32
        } else {
            chunk_id
        };
        let raw_before = space_before_in * PT_PER_IN;
        let raw_after = space_after_in * PT_PER_IN;
        sb.shape.text.para_styles.push(ParaStyle {
            ix,
            align,
            indent_first_in,
            indent_left_in,
            indent_right_in,
            space_before_pt: if raw_before.is_finite() { raw_before.clamp(0.0, 10_000.0) } else { 0.0 },
            space_after_pt: if raw_after.is_finite() { raw_after.clamp(0.0, 10_000.0) } else { 0.0 },
            line_spacing: if line_spacing > 0.0 { line_spacing } else { 1.2 },
        });
        sb.para_runs.push((char_count, ix));
        Ok(())
    }

    fn parse_geom_row_chunk(
        &mut self,
        ctype: u32,
        data: &[u8],
        sb: &mut ShapeBuilder,
    ) -> Result<(), VsdError> {
        if sb.shape.geoms.is_empty() {
            sb.shape.geoms.push(GeomSection { ix: 0, ..Default::default() });
            sb.geom_count = 1;
        }
        let Some(sec) = sb.shape.geoms.last_mut() else {
            return Ok(());
        };
        if sec.rows.len() >= MAX_GEOM_ROWS {
            return Err(VsdError::Limit("exceeds MAX_GEOM_ROWS".into()));
        }
        let row = match ctype {
            chunk_type::MOVE_TO => {
                GeomRow::MoveTo { x: read_f64(data, 0)?, y: read_f64(data, 8)? }
            }
            chunk_type::LINE_TO => {
                GeomRow::LineTo { x: read_f64(data, 0)?, y: read_f64(data, 8)? }
            }
            chunk_type::REL_MOVE_TO => {
                GeomRow::RelMoveTo { x: read_f64(data, 0)?, y: read_f64(data, 8)? }
            }
            chunk_type::REL_LINE_TO => {
                GeomRow::RelLineTo { x: read_f64(data, 0)?, y: read_f64(data, 8)? }
            }
            chunk_type::ARC_TO => GeomRow::ArcTo {
                x: read_f64(data, 0)?,
                y: read_f64(data, 8)?,
                a: read_f64(data, 16)?,
            },
            chunk_type::INFINITE_LINE => GeomRow::InfiniteLine {
                x: read_f64(data, 0)?,
                y: read_f64(data, 8)?,
                a: read_f64(data, 16)?,
                b: read_f64(data, 24)?,
            },
            chunk_type::ELLIPSE => GeomRow::Ellipse {
                x: read_f64(data, 0)?,
                y: read_f64(data, 8)?,
                a: read_f64(data, 16)?,
                b: read_f64(data, 24)?,
                c: read_f64(data, 32)?,
                d: read_f64(data, 40)?,
            },
            chunk_type::ELLIPTICAL_ARC_TO => GeomRow::EllipticalArcTo {
                x: read_f64(data, 0)?,
                y: read_f64(data, 8)?,
                a: read_f64(data, 16)?,
                b: read_f64(data, 24)?,
                c: read_f64(data, 32)?,
                d: read_f64(data, 40)?,
            },
            chunk_type::REL_ELLIPTICAL_ARC_TO => GeomRow::RelEllipticalArcTo {
                x: read_f64(data, 0)?,
                y: read_f64(data, 8)?,
                a: read_f64(data, 16)?,
                b: read_f64(data, 24)?,
                c: read_f64(data, 32)?,
                d: read_f64(data, 40)?,
            },
            chunk_type::REL_CUB_BEZ_TO => GeomRow::RelCubBezTo {
                x: read_f64(data, 0)?,
                y: read_f64(data, 8)?,
                a: read_f64(data, 16)?,
                b: read_f64(data, 24)?,
                c: read_f64(data, 32)?,
                d: read_f64(data, 40)?,
            },
            chunk_type::REL_QUAD_BEZ_TO => GeomRow::RelQuadBezTo {
                x: read_f64(data, 0)?,
                y: read_f64(data, 8)?,
                a: read_f64(data, 16)?,
                b: read_f64(data, 24)?,
            },
            chunk_type::POLYLINE_TO => {
                if data.len() < 22 {
                    return Err(VsdError::Bad("truncated PolylineTo chunk".into()));
                }
                let x = read_f64(data, 0)?;
                let y = read_f64(data, 8)?;
                let x_rel = data[16] == 0;
                let y_rel = data[17] == 0;
                let count = read_u32(data, 18)? as usize;
                if count > MAX_CTRL_PTS {
                    return Err(VsdError::Limit("PolylineTo exceeds MAX_CTRL_PTS".into()));
                }
                let needed = count
                    .checked_mul(16)
                    .and_then(|n| n.checked_add(22))
                    .ok_or_else(|| VsdError::Bad("PolylineTo size overflow".into()))?;
                if needed > data.len() {
                    return Err(VsdError::Bad("truncated PolylineTo point list".into()));
                }
                let mut pts = Vec::with_capacity(count);
                for i in 0..count {
                    let o = 22 + i * 16;
                    pts.push((read_f64(data, o)?, read_f64(data, o + 8)?));
                }
                GeomRow::PolylineTo { x, y, x_rel, y_rel, pts }
            }
            chunk_type::NURBS_TO => {
                if data.len() < 56 {
                    return Err(VsdError::Bad("truncated NURBSTo chunk".into()));
                }
                let x = read_f64(data, 0)?;
                let y = read_f64(data, 8)?;
                let a = read_f64(data, 16)?;
                let b = read_f64(data, 24)?;
                let c = read_f64(data, 32)?;
                let d = read_f64(data, 40)?;
                let deg_u16 = read_u16(data, 48)?;
                if !(1..=25).contains(&deg_u16) {
                    return Err(VsdError::Bad(format!("invalid NURBS degree {deg_u16}")));
                }
                if b <= 0.0 || d <= 0.0 {
                    return Err(VsdError::Bad("NURBS endpoint weight must be > 0".into()));
                }
                let x_rel = data[50] == 0;
                let y_rel = data[51] == 0;
                let count = read_u32(data, 52)? as usize;
                if count > MAX_CTRL_PTS {
                    return Err(VsdError::Limit("NURBSTo exceeds MAX_CTRL_PTS".into()));
                }
                let needed = count
                    .checked_mul(32)
                    .and_then(|n| n.checked_add(56))
                    .ok_or_else(|| VsdError::Bad("NURBSTo size overflow".into()))?;
                if needed > data.len() {
                    return Err(VsdError::Bad("truncated NURBSTo control points".into()));
                }
                let mut pts = Vec::with_capacity(count);
                let mut prev_knot = c;
                for i in 0..count {
                    let o = 56 + i * 32;
                    let px = read_f64(data, o)?;
                    let py = read_f64(data, o + 8)?;
                    let knot = read_f64(data, o + 16)?;
                    let weight = read_f64(data, o + 24)?;
                    if weight <= 0.0 {
                        return Err(VsdError::Bad("NURBS control point weight must be > 0".into()));
                    }
                    if knot < prev_knot {
                        return Err(VsdError::Bad("NURBS knot vector must be non-decreasing".into()));
                    }
                    prev_knot = knot;
                    pts.push(NurbsPoint { x: px, y: py, knot, weight });
                }
                if a < prev_knot {
                    return Err(VsdError::Bad("NURBS terminal knot precedes control knots".into()));
                }
                GeomRow::NurbsTo {
                    x,
                    y,
                    a,
                    b,
                    c,
                    d,
                    degree: deg_u16 as u8,
                    x_rel,
                    y_rel,
                    pts,
                }
            }
            chunk_type::SPLINE_START => {
                if data.len() < 42 {
                    return Err(VsdError::Bad("truncated SplineStart chunk".into()));
                }
                let x = read_f64(data, 0)?;
                let y = read_f64(data, 8)?;
                let a = read_f64(data, 16)?;
                let b = read_f64(data, 24)?;
                let c = read_f64(data, 32)?;
                let deg_u16 = read_u16(data, 40)?;
                if !(1..=25).contains(&deg_u16) {
                    return Err(VsdError::Bad(format!("invalid SplineStart degree {deg_u16}")));
                }
                sb.has_spline_start = true;
                GeomRow::SplineStart { x, y, a, b, c, d: deg_u16 as u8 }
            }
            chunk_type::SPLINE_KNOT => {
                if !sb.has_spline_start {
                    self.loaded
                        .report
                        .note(Kind::Approximate, "orphan SplineKnot row without SplineStart");
                    return Ok(());
                }
                GeomRow::SplineKnot {
                    x: read_f64(data, 0)?,
                    y: read_f64(data, 8)?,
                    a: read_f64(data, 16)?,
                }
            }
            _ => return Ok(()),
        };
        if let Some(sec) = sb.shape.geoms.last_mut() {
            sec.rows.push(row);
        }
        Ok(())
    }

    fn guard_backpage_cycles(&mut self) {
        // First-wins map matching `Diagram::page(id)` (`.iter().find(...)`).
        let mut by_id: HashMap<PageId, Option<PageId>> = HashMap::new();
        for p in &self.doc.pages {
            by_id.entry(p.id).or_insert(p.back_page);
        }
        let mut to_clear: HashSet<usize> = HashSet::new();

        for (idx, p) in self.doc.pages.iter().enumerate() {
            let mut cur = p.back_page;
            let mut seen = HashSet::new();
            seen.insert(p.id);
            let mut steps = 0usize;
            while let Some(bp) = cur {
                steps += 1;
                if !seen.insert(bp) || steps > MAX_INHERIT_DEPTH {
                    to_clear.insert(idx);
                    break;
                }
                cur = by_id.get(&bp).copied().flatten();
            }
        }
        for (idx, p) in self.doc.pages.iter_mut().enumerate() {
            if to_clear.contains(&idx) {
                p.back_page = None;
                self.loaded.report.note_at(
                    Kind::Approximate,
                    "cyclic or deep BackPage chain broken",
                    || format!("Page {}", p.id),
                );
            }
        }
    }

    fn note_unmodeled_chunk(&mut self, ctype: u32) {
        self.loaded.report.note_at(
            Kind::Approximate,
            "unmodeled legacy VSD chunk",
            || format!("0x{ctype:04X}"),
        );
    }
}

fn opt_id(v: u32) -> Option<u32> {
    (v != NO_ID).then_some(v)
}

fn decode_cp1252_checked(slice: &[u8], existing_len: usize) -> Result<String, VsdError> {
    let mut s = String::with_capacity(slice.len());
    for &b in slice {
        let c = cp1252_char(b);
        if existing_len
            .saturating_add(s.len())
            .saturating_add(c.len_utf8())
            > MAX_TEXT_PER_SHAPE
        {
            return Err(VsdError::Limit("exceeds MAX_TEXT_PER_SHAPE".into()));
        }
        s.push(c);
    }
    Ok(s)
}

/// Detects Placeable WMF (`D7 CD C6 9A`) or Standard WMF (`01 00 09 00` / `02 00 09 00`).
fn is_wmf_bytes(b: &[u8]) -> bool {
    if b.starts_with(&[0xD7, 0xCD, 0xC6, 0x9A]) {
        return true;
    }
    b.len() >= 18
        && (b.starts_with(&[0x01, 0x00, 0x09, 0x00]) || b.starts_with(&[0x02, 0x00, 0x09, 0x00]))
        && matches!(b.get(4..6), Some([0x00, 0x01]) | Some([0x00, 0x03]))
}

/// Detects Enhanced Metafile (`EMR_HEADER` record type `0x00000001` + `" EMF"` signature at +40).
fn is_emf_bytes(b: &[u8]) -> bool {
    b.len() >= 44
        && b.starts_with(&[0x01, 0x00, 0x00, 0x00])
        && b.get(40..44) == Some(b" EMF")
}

/// Detects an OLE2 compound file header (`D0 CF 11 E0 A1 B1 1A E1`).
fn is_ole_bytes(b: &[u8]) -> bool {
    b.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1])
}

/// Sniffs explicitly supported safe raster formats (never WMF/EMF).
fn is_safe_raster_magic(b: &[u8]) -> bool {
    b.starts_with(b"\x89PNG\r\n\x1a\n")
        || b.starts_with(&[0xFF, 0xD8, 0xFF])
        || b.starts_with(b"GIF87a")
        || b.starts_with(b"GIF89a")
        || (b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP"))
        || b.starts_with(b"BM")
        || b.starts_with(b"II*\0")
        || b.starts_with(b"MM\0*")
}

/// Splits `text` cleanly along `CharIX` and `ParaIX` character spans into `ShapeText::runs`,
/// always respecting UTF-8 char boundaries and enforcing `MAX_TEXT_RUNS`.
fn build_text_runs(
    text: &str,
    char_runs: &[(usize, u32)],
    para_runs: &[(usize, u32)],
    out: &mut ShapeText,
) -> Result<(), VsdError> {
    if out.char_styles.is_empty() {
        out.char_styles.push(CharStyle::default());
    }
    if out.para_styles.is_empty() {
        out.para_styles.push(ParaStyle::default());
    }

    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let total_chars = chars.len();
    if total_chars == 0 {
        return Ok(());
    }

    let default_cp = out.char_styles.first().map(|c| c.ix).unwrap_or(0);
    let default_pp = out.para_styles.first().map(|p| p.ix).unwrap_or(0);

    // Compute sorted unique character boundary offsets in `0..=total_chars`.
    let mut cuts = vec![0usize, total_chars];
    let mut acc = 0usize;
    for &(cnt, _) in char_runs {
        acc = acc.saturating_add(cnt).min(total_chars);
        cuts.push(acc);
    }
    let mut acc_p = 0usize;
    for &(cnt, _) in para_runs {
        acc_p = acc_p.saturating_add(cnt).min(total_chars);
        cuts.push(acc_p);
    }
    cuts.sort_unstable();
    cuts.dedup();

    let style_at = |pos: usize, spans: &[(usize, u32)], fallback: u32| -> u32 {
        let mut cursor = 0usize;
        let mut last = fallback;
        for &(cnt, ix) in spans {
            last = ix;
            let next = cursor.saturating_add(cnt);
            if pos < next {
                return ix;
            }
            cursor = next;
        }
        last
    };

    for win in cuts.windows(2) {
        let (c0, c1) = (win[0], win[1]);
        if c0 >= c1 {
            continue;
        }
        if out.runs.len() >= MAX_TEXT_RUNS {
            return Err(VsdError::Limit("text runs exceed 65536 limit".into()));
        }
        let b0 = chars[c0].0;
        let b1 = if c1 < total_chars { chars[c1].0 } else { text.len() };
        let slice = &text[b0..b1];
        if slice.is_empty() {
            continue;
        }
        let char_ix = style_at(c0, char_runs, default_cp);
        let para_ix = style_at(c0, para_runs, default_pp);
        out.runs.push(TextRun {
            text: slice.to_string(),
            char_ix,
            para_ix,
            field_ix: None,
        });
    }
    Ok(())
}

// ── Unit Tests & Clean-Room Synthetic VSD Builder ────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cfb;
    use officina_diagram::native::{read_diagram, write_diagram};

    fn push_str(buf: &mut Vec<u8>, s: &str, v11: bool) {
        if v11 {
            let bytes: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            buf.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
            buf.extend_from_slice(&bytes);
        } else {
            let bytes = s.as_bytes();
            buf.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
            buf.extend_from_slice(bytes);
        }
    }

    fn make_chunk(ctype: u32, id: u32, level: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(19 + payload.len());
        out.extend_from_slice(&ctype.to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&level.to_le_bytes());
        out.push(0u8);
        out.extend_from_slice(payload);
        out
    }

    fn encode_ptr(ptr: Pointer, v11: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if v11 {
            out.extend_from_slice(&ptr.ptr_type.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&ptr.offset.to_le_bytes());
            out.extend_from_slice(&ptr.length.to_le_bytes());
            out.extend_from_slice(&ptr.format.to_le_bytes());
        } else {
            out.extend_from_slice(&ptr.ptr_type.to_le_bytes());
            out.extend_from_slice(&ptr.format.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&ptr.offset.to_le_bytes());
            out.extend_from_slice(&ptr.length.to_le_bytes());
        }
        out
    }

    fn make_ptr_list(ptrs: &[Pointer], v11: bool) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&4u32.to_le_bytes()); // list_off = 4
        out.extend_from_slice(&(ptrs.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // shift_count = 0
        for &p in ptrs {
            out.extend_from_slice(&encode_ptr(p, v11));
        }
        out
    }

    fn build_visio_stream(
        version: u8,
        compressed: bool,
        top_streams: Vec<(u32, Vec<u8>, bool)>,
    ) -> Vec<u8> {
        let v11 = version == VSD_VERSION_11;
        let hdr_len = if v11 { 0x36 } else { 0x34 };
        let mut stream = vec![0u8; hdr_len];
        stream[..20].copy_from_slice(VSD_SIGNATURE);
        stream[0x1A] = version;

        let mut ptrs = Vec::new();
        for (stype, raw, is_list) in top_streams {
            let payload = if compressed { compress_lzss(&raw) } else { raw };
            let offset = stream.len() as u32;
            let length = payload.len() as u32;
            stream.extend_from_slice(&payload);
            let mut format = if is_list { PTR_FMT_POINTER_LIST } else { PTR_FMT_CHUNK_STREAM };
            if compressed {
                format |= PTR_FMT_COMPRESSED;
            }
            ptrs.push(Pointer { ptr_type: stype, offset, length, format });
        }

        let trailer_raw = make_ptr_list(&ptrs, v11);
        let trailer_payload = if compressed { compress_lzss(&trailer_raw) } else { trailer_raw };
        let trailer_off = stream.len() as u32;
        let trailer_len = trailer_payload.len() as u32;
        stream.extend_from_slice(&trailer_payload);

        let mut t_fmt = PTR_FMT_POINTER_LIST;
        if compressed {
            t_fmt |= PTR_FMT_COMPRESSED;
        }
        let t_ptr = Pointer {
            ptr_type: stream_type::TRAILER,
            offset: trailer_off,
            length: trailer_len,
            format: t_fmt,
        };
        let encoded_t = encode_ptr(t_ptr, v11);
        stream[0x24..0x24 + encoded_t.len()].copy_from_slice(&encoded_t);
        let total = stream.len() as u32;
        stream[0x1C..0x20].copy_from_slice(&total.to_le_bytes());
        stream
    }

    fn make_summary_info(title: &str) -> Vec<u8> {
        let mut out = vec![0u8; 48];
        out[0..2].copy_from_slice(&0xFFFEu16.to_le_bytes()); // byte order
        out[2..4].copy_from_slice(&0u16.to_le_bytes()); // format
        out[24..28].copy_from_slice(&1u32.to_le_bytes()); // 1 section
        out[28..44].copy_from_slice(&FMTID_SUMMARY_INFO);
        out[44..48].copy_from_slice(&48u32.to_le_bytes()); // section offset = 48

        let mut sec = Vec::new();
        let t_bytes: Vec<u8> = title
            .as_bytes()
            .iter()
            .copied()
            .chain(std::iter::once(0u8))
            .collect();
        let prop_rel_off = 16u32; // 8-byte sec header + 8-byte prop entry
        let sec_size = prop_rel_off + 8 + t_bytes.len() as u32;
        sec.extend_from_slice(&sec_size.to_le_bytes());
        sec.extend_from_slice(&1u32.to_le_bytes()); // num_props = 1
        sec.extend_from_slice(&2u32.to_le_bytes()); // PIDSI_TITLE
        sec.extend_from_slice(&prop_rel_off.to_le_bytes());
        sec.extend_from_slice(&0x001Eu32.to_le_bytes()); // VT_LPSTR
        sec.extend_from_slice(&(t_bytes.len() as u32).to_le_bytes());
        sec.extend_from_slice(&t_bytes);
        out.extend_from_slice(&sec);
        out
    }

    #[test]
    fn lzss_roundtrip_and_truncation_safety() {
        let sample = b"Visio (TM) Drawing\r\nShape Shape Shape Geometry Geometry 01234567890123456789 \
            repeated repeated repeated repeated end!";
        let compressed = compress_lzss(sample);
        assert!(compressed.len() < sample.len());
        let restored = decompress_lzss(&compressed, MAX_VSD_STREAM_BYTES).expect("decompress");
        assert_eq!(restored, sample);

        // Truncated compressed stream at every single byte offset must never panic.
        for cut in 0..compressed.len() {
            let _ = decompress_lzss(&compressed[..cut], MAX_VSD_STREAM_BYTES);
        }
    }

    #[test]
    fn lzss_decompression_bomb_rejected() {
        // Each 17-byte block (flag=0x00 + 8x [0x00, 0x0F] backrefs) expands to 8*18 = 144 bytes (~8.47x > 8x ratio guard).
        let mut block = [0u8; 17];
        for k in 0..8 {
            block[1 + 2 * k + 1] = 0x0F;
        }
        let mut bomb = Vec::with_capacity(17 * 8_000);
        for _ in 0..8_000 {
            bomb.extend_from_slice(&block);
        }
        let err = decompress_lzss(&bomb, MAX_VSD_STREAM_BYTES).unwrap_err();
        assert!(matches!(err, VsdError::Limit(_)), "got {err}");
    }

    #[test]
    fn vsd_v11_compressed_end_to_end_with_geometry_glue_text_and_props() {
        let v11 = true;

        // Colors chunk
        let mut col_p = Vec::new();
        col_p.extend_from_slice(&3u32.to_le_bytes());
        col_p.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // 0: black
        col_p.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0x00]); // 1: white
        col_p.extend_from_slice(&[0x25, 0x63, 0xEB, 0x00]); // 2: Atrium blue
        let colors_stream = make_chunk(chunk_type::COLORS, 0, 1, &col_p);

        // FontNames chunk
        let mut fn_p = Vec::new();
        fn_p.extend_from_slice(&1u16.to_le_bytes());
        fn_p.extend_from_slice(&0u16.to_le_bytes());
        push_str(&mut fn_p, "IBM Plex Sans", v11);
        let fonts_stream = make_chunk(chunk_type::FACE_NAME, 1, 1, &fn_p);

        // Page 1 stream
        let mut page1 = Vec::new();
        let mut pg_hdr = vec![0u8]; // foreground
        pg_hdr.extend_from_slice(&NO_ID.to_le_bytes());
        push_str(&mut pg_hdr, "Network", v11);
        page1.extend(make_chunk(chunk_type::PAGE, 1, 1, &pg_hdr));

        let mut pp = Vec::new();
        pp.extend_from_slice(&14.0f64.to_le_bytes());
        pp.extend_from_slice(&10.0f64.to_le_bytes());
        page1.extend(make_chunk(chunk_type::PAGE_PROPS, 0, 2, &pp));

        // Layer 0
        let mut lay = vec![2u8, 0, 0, 0, 0x37, 0]; // palette 2, visible+print+active+snap+glue
        push_str(&mut lay, "CoreNodes", v11);
        page1.extend(make_chunk(chunk_type::LAYER, 0, 2, &lay));

        // Shape 1 with XForm, Line, Fill, Geom (MoveTo, LineTo, ArcTo, Ellipse, PolylineTo, NURBSTo, Spline), Text UTF-16LE + CharIX/ParaIX, Prop
        let mut sh1 = Vec::new();
        for v in [NO_ID, NO_ID, NO_ID, NO_ID, NO_ID, NO_ID] {
            sh1.extend_from_slice(&v.to_le_bytes());
        }
        push_str(&mut sh1, "Router", v11);
        page1.extend(make_chunk(chunk_type::SHAPE, 1, 2, &sh1));

        let mut xf = Vec::new();
        for f in [3.0f64, 5.0, 2.0, 1.0, 1.0, 0.5, 0.0] {
            xf.extend_from_slice(&f.to_le_bytes());
        }
        xf.extend_from_slice(&[0, 0]);
        page1.extend(make_chunk(chunk_type::XFORM, 0, 3, &xf));

        let mut line = Vec::new();
        line.extend_from_slice(&(1.5 / PT_PER_IN).to_le_bytes());
        line.extend_from_slice(&[2, 0, 0, 0, 0, 1]); // palette 2, solid
        line.extend_from_slice(&0.05f64.to_le_bytes());
        line.extend_from_slice(&[0, 4, 2, 2, 0]);
        page1.extend(make_chunk(chunk_type::LINE, 0, 3, &line));

        let fill = vec![0xFF, 0xDB, 0xEA, 0xFE, 0, 1, 0xFF, 0xFF, 0xFF, 0, 1];
        page1.extend(make_chunk(chunk_type::FILL, 0, 3, &fill));

        let mut lmem = Vec::new();
        push_str(&mut lmem, "0", v11);
        page1.extend(make_chunk(chunk_type::LAYER_MEM, 0, 3, &lmem));

        page1.extend(make_chunk(chunk_type::GEOM, 0, 3, &[0]));
        let mut mt = Vec::new();
        mt.extend_from_slice(&0.0f64.to_le_bytes());
        mt.extend_from_slice(&0.0f64.to_le_bytes());
        page1.extend(make_chunk(chunk_type::MOVE_TO, 1, 4, &mt));
        let mut lt = Vec::new();
        lt.extend_from_slice(&2.0f64.to_le_bytes());
        lt.extend_from_slice(&0.0f64.to_le_bytes());
        page1.extend(make_chunk(chunk_type::LINE_TO, 2, 4, &lt));
        let mut arc = Vec::new();
        for f in [2.0f64, 1.0, 0.15] {
            arc.extend_from_slice(&f.to_le_bytes());
        }
        page1.extend(make_chunk(chunk_type::ARC_TO, 3, 4, &arc));

        // UTF-16LE text "Edge Café"
        let text_str = "Edge Café";
        let utf16: Vec<u8> = text_str.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let mut txt = Vec::new();
        txt.extend_from_slice(&(text_str.encode_utf16().count() as u32).to_le_bytes());
        txt.extend_from_slice(&2u32.to_le_bytes());
        txt.extend_from_slice(&utf16);
        page1.extend(make_chunk(chunk_type::TEXT, 0, 3, &txt));

        let mut cix = Vec::new();
        cix.extend_from_slice(&9u32.to_le_bytes());
        cix.extend_from_slice(&1u16.to_le_bytes());
        cix.extend_from_slice(&[0xFF, 0x11, 0x18, 0x27, 0, 0x01]); // bold
        cix.extend_from_slice(&(12.0 / PT_PER_IN).to_le_bytes());
        page1.extend(make_chunk(chunk_type::CHAR_IX, 0, 3, &cix));

        let mut pix = Vec::new();
        pix.extend_from_slice(&9u32.to_le_bytes());
        for f in [0.0f64, 0.0, 0.0, 0.0, 0.0, 1.2] {
            pix.extend_from_slice(&f.to_le_bytes());
        }
        pix.push(1); // center
        page1.extend(make_chunk(chunk_type::PARA_IX, 0, 3, &pix));

        let mut prop = vec![0u8, 0, 0];
        push_str(&mut prop, "Role", v11);
        push_str(&mut prop, "Node Role", v11);
        push_str(&mut prop, "Ingress", v11);
        push_str(&mut prop, "", v11);
        push_str(&mut prop, "", v11);
        page1.extend(make_chunk(chunk_type::PROP, 0, 3, &prop));

        // Shape 2: 1D connector glued to Shape 1
        let mut sh2 = Vec::new();
        for v in [NO_ID, NO_ID, NO_ID, NO_ID, NO_ID, NO_ID] {
            sh2.extend_from_slice(&v.to_le_bytes());
        }
        push_str(&mut sh2, "Link1", v11);
        page1.extend(make_chunk(chunk_type::SHAPE, 2, 2, &sh2));

        let mut xf1d = Vec::new();
        for f in [4.0f64, 5.0, 8.0, 5.0] {
            xf1d.extend_from_slice(&f.to_le_bytes());
        }
        page1.extend(make_chunk(chunk_type::XFORM_1D, 0, 3, &xf1d));

        let mut conn = Vec::new();
        conn.extend_from_slice(&2u32.to_le_bytes());
        conn.extend_from_slice(&FROM_PART_BEGIN.to_le_bytes());
        conn.extend_from_slice(&1u32.to_le_bytes());
        conn.extend_from_slice(&TO_PART_WHOLE_SHAPE.to_le_bytes());
        page1.extend(make_chunk(chunk_type::CONNECT, 0, 2, &conn));

        // Unknown legacy chunk to verify zero silent drops
        page1.extend(make_chunk(0x9999, 0, 2, &[1, 2, 3, 4]));

        let visio_doc = build_visio_stream(
            VSD_VERSION_11,
            true,
            vec![
                (stream_type::COLORS, colors_stream, false),
                (stream_type::FONT_NAMES, fonts_stream, false),
                (stream_type::PAGE, page1, false),
            ],
        );
        let summary = make_summary_info("VSD v11 Test Drawing");
        let cfb_bytes = cfb::write(&[
            ("VisioDocument", &visio_doc),
            ("\x05SummaryInformation", &summary),
        ]);

        let (doc, loaded) = read(&cfb_bytes).expect("read v11 compressed .vsd");
        assert_eq!(loaded.version, 11);
        assert_eq!(doc.title, "VSD v11 Test Drawing");
        assert_eq!(doc.pages.len(), 1);
        assert_eq!(doc.palette[2], 0x2563EB);
        assert_eq!(doc.face_names, vec!["IBM Plex Sans"]);
        let p = &doc.pages[0];
        assert_eq!(p.name, "Network");
        assert!((p.width_in - 14.0).abs() < 1e-9);
        assert_eq!(p.layers.len(), 1);
        assert_eq!(p.connects.len(), 1);
        let s1 = p.shape(1).expect("shape 1");
        assert_eq!(s1.name, "Router");
        assert_eq!(s1.text.plain_string(), "Edge Café");
        assert!(s1.text.char_styles[0].bold);
        assert_eq!(s1.text.char_styles[0].font, "IBM Plex Sans");
        assert_eq!(s1.properties[0].value, "Ingress");
        assert_eq!(s1.geoms[0].rows.len(), 3);
        assert_eq!(s1.layer_members, vec![0]);
        let s2 = p.shape(2).expect("shape 2");
        assert!(s2.is_1d);
        assert!(loaded.report.lines().iter().any(|l| l.starts_with("approximate\t") && l.contains("0x9999")));

        // Round-trip through native `.odiagram`
        let native = write_diagram(&doc, None).expect("write .odiagram");
        let rt = read_diagram(&native).expect("read .odiagram");
        assert_eq!(rt.pages.len(), 1);
        assert_eq!(rt.pages[0].shapes.len(), 2);
    }

    #[test]
    fn rejects_unsupported_version_and_non_visio_ole2() {
        let non_visio = cfb::write(&[("WordDocument", b"not a visio file")]);
        assert!(matches!(read(&non_visio), Err(VsdError::Bad(_))));

        let mut bad_ver = vec![0u8; 64];
        bad_ver[..20].copy_from_slice(VSD_SIGNATURE);
        bad_ver[0x1A] = 5; // unsupported Visio v5
        let cfb_v5 = cfb::write(&[("VisioDocument", &bad_ver)]);
        assert!(matches!(read(&cfb_v5), Err(VsdError::UnsupportedVersion(5))));
    }

    #[test]
    fn vsd_cp1252_utf16le_and_inert_wmf_emf_foreign_blobs() {
        let mut page1 = Vec::new();
        let mut pg = vec![0u8];
        pg.extend_from_slice(&NO_ID.to_le_bytes());
        push_str(&mut pg, "LegacyCP", false);
        page1.extend(make_chunk(chunk_type::PAGE, 1, 1, &pg));

        // Shape 1: Windows-1252 with 0x80 (€) and 0x93/0x94 (“ ”) smart quotes.
        let mut sh1 = Vec::new();
        for _ in 0..6 {
            sh1.extend_from_slice(&NO_ID.to_le_bytes());
        }
        push_str(&mut sh1, "EuroBox", false);
        page1.extend(make_chunk(chunk_type::SHAPE, 1, 2, &sh1));
        let cp1252 = b"Price \x8099 \x93quoted\x94";
        let mut t1 = Vec::new();
        t1.extend_from_slice(&(cp1252.len() as u32).to_le_bytes());
        t1.extend_from_slice(&0u32.to_le_bytes());
        t1.extend_from_slice(cp1252);
        page1.extend(make_chunk(chunk_type::TEXT, 0, 3, &t1));

        // Shape 2: UTF-16LE with an unpaired high surrogate and trailing odd byte (zero panics).
        let mut sh2 = Vec::new();
        for _ in 0..6 {
            sh2.extend_from_slice(&NO_ID.to_le_bytes());
        }
        push_str(&mut sh2, "Utf16Box", false);
        page1.extend(make_chunk(chunk_type::SHAPE, 2, 2, &sh2));
        let mut raw_u16 = Vec::new();
        for u in "Node ".encode_utf16() {
            raw_u16.extend_from_slice(&u.to_le_bytes());
        }
        raw_u16.extend_from_slice(&0xD800u16.to_le_bytes()); // lone high surrogate -> U+FFFD
        raw_u16.push(0x41); // trailing odd byte -> safely ignored
        let mut t2 = Vec::new();
        t2.extend_from_slice(&0u32.to_le_bytes());
        t2.extend_from_slice(&2u32.to_le_bytes()); // explicit UTF-16LE
        t2.extend_from_slice(&raw_u16);
        page1.extend(make_chunk(chunk_type::TEXT, 0, 3, &t2));

        // Shape 3: Foreign shape with Placeable WMF blob -> must be Kind::Inert, not in doc.media.
        let mut sh3 = Vec::new();
        for _ in 0..6 {
            sh3.extend_from_slice(&NO_ID.to_le_bytes());
        }
        push_str(&mut sh3, "WmfShape", false);
        page1.extend(make_chunk(chunk_type::FOREIGN, 3, 2, &sh3));
        let mut wmf_blob = vec![0x00, 0x00, 0x05, 0x00]; // type=0 (Metafile), format=5 (WMF)
        wmf_blob.extend_from_slice(&[0xD7, 0xCD, 0xC6, 0x9A, 0, 0, 0, 0, 10, 0, 10, 0]);
        page1.extend(make_chunk(chunk_type::FOREIGN_DATA, 0, 3, &wmf_blob));

        // Shape 4: Foreign shape with EMF blob -> must be Kind::Inert, not in doc.media.
        let mut sh4 = Vec::new();
        for _ in 0..6 {
            sh4.extend_from_slice(&NO_ID.to_le_bytes());
        }
        push_str(&mut sh4, "EmfShape", false);
        page1.extend(make_chunk(chunk_type::FOREIGN, 4, 2, &sh4));
        let mut emf_blob = vec![0u8; 48];
        emf_blob[0..4].copy_from_slice(&1u32.to_le_bytes()); // EMR_HEADER
        emf_blob[40..44].copy_from_slice(b" EMF");
        page1.extend(make_chunk(chunk_type::FOREIGN_DATA, 0, 3, &emf_blob));

        let vdoc = build_visio_stream(
            VSD_VERSION_6,
            false,
            vec![(stream_type::PAGE, page1, false)],
        );
        let cfb_bytes = cfb::write(&[("VisioDocument", &vdoc)]);
        let (doc, loaded) = read(&cfb_bytes).expect("read v6 cp1252 + wmf/emf");
        assert_eq!(doc.pages[0].shape(1).unwrap().text.plain_string(), "Price €99 \u{201C}quoted\u{201D}");
        assert_eq!(doc.pages[0].shape(2).unwrap().text.plain_string(), "Node \u{FFFD}");
        assert!(doc.media.is_empty(), "WMF/EMF must never enter doc.media");
        assert!(matches!(doc.pages[0].shape(3).unwrap().kind, ShapeKind::Foreign { media: None }));
        assert!(matches!(doc.pages[0].shape(4).unwrap().kind, ShapeKind::Foreign { media: None }));
        assert!(
            loaded.report.lines().iter().any(|l| l.starts_with("inert\t") && l.contains("WMF/EMF")),
            "expected Kind::Inert WMF/EMF note, got: {:?}",
            loaded.report.lines()
        );
    }
}
