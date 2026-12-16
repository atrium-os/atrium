//! The shared-memory frame slot: one packed `fresco_compute::Frame`.
//!
//! Layout (little endian, std430 structs as `fresco_compute` defines them):
//!
//! | bytes | what |
//! |---|---|
//! | 0..32 | [`SlotHeader`]: magic, seq, op, tex and texel counts |
//! | 32..96 | the frame `Header` |
//! | 96.. | `ops` (80 B each), then `tex` (16 B each), then `texels` (4 B each) |
//!
//! The broker allocates the slots, so it knows their size; it copies the
//! used bytes out first and only then parses that copy ([`read`]). The lut
//! is never read from the slot: the broker uses its own.
//!
//! In pixel mode (`CLIENT.pixels`, the compute renderer) a slot holds the
//! window's finished pixels instead: a 32-byte [`SlotHeader`]-sized header
//! (magic `FRP1`, seq, width, height, damage rect or zeros), then `width * height` BGRA8
//! words ([`write_pixels`], [`read_pixels`]). Any bytes are valid pixels, so
//! the broker checks only the header against the size it decided.

use fresco_compute::{bytes_of, lut, Frame, Header, Op};

pub const MAGIC: u32 = u32::from_le_bytes(*b"FRS1");
/// Default slot size: room for a 1080p RGBA texture and 64K ops.
pub const DEFAULT_SLOT_BYTES: u32 = 24 << 20;
const SLOT_HDR: usize = 32;
const FRAME_HDR: usize = 64;
const OP: usize = 80;

/// The slot's own header.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(C)]
pub struct SlotHeader {
    pub magic: u32,
    pub seq: u32,
    pub n_ops: u32,
    pub n_tex: u32,
    pub n_texels: u32,
    pub _pad: [u32; 3],
}

/// Overflow-safe byte size for a frame slot holding `(n_ops, n_tex, n_texels)`.
pub(crate) fn checked_frame_slot_bytes(
    n_ops: usize,
    n_tex: usize,
    n_texels: usize,
) -> Option<usize> {
    SLOT_HDR
        .checked_add(FRAME_HDR)?
        .checked_add(n_ops.checked_mul(OP)?)?
        .checked_add(n_tex.checked_mul(16)?)?
        .checked_add(n_texels.checked_mul(4)?)
}

/// Bytes `f` takes in a slot.
pub fn bytes_needed(f: &Frame) -> usize {
    checked_frame_slot_bytes(f.ops.len(), f.tex.len(), f.texels.len()).unwrap_or(usize::MAX)
}

/// Write `f` (sequence `seq`) into `slot`. Renderer side.
pub fn write(slot: &mut [u8], f: &Frame, seq: u32) -> Result<(), &'static str> {
    let needed = checked_frame_slot_bytes(f.ops.len(), f.tex.len(), f.texels.len())
        .ok_or("frame larger than the slot")?;
    if needed > slot.len() {
        return Err("frame larger than the slot");
    }
    let h = SlotHeader {
        magic: MAGIC,
        seq,
        n_ops: f.ops.len() as u32,
        n_tex: f.tex.len() as u32,
        n_texels: f.texels.len() as u32,
        _pad: [0; 3],
    };
    let mut at = 0;
    for part in [bytes_of(&[h]), bytes_of(&[f.header]), bytes_of(&f.ops), bytes_of(&f.tex), bytes_of(&f.texels)] {
        slot[at..at + part.len()].copy_from_slice(&part);
        at += part.len();
    }
    Ok(())
}

fn words(b: &[u8]) -> impl Iterator<Item = u32> + '_ {
    b.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap()))
}

/// Copy the frame out of `slot` and check it. Broker side: `slot` may be
/// changing under us, so it is read once, by `copy_from_slice`, into
/// broker memory, and everything after looks only at that copy. The frame
/// must be for a `width` x `height` surface (pitch = width): the broker
/// decided that size, the renderer only fills it. On success the frame
/// has passed `Frame::validate` and carries the broker's own lut.
pub fn read(slot: &[u8], width: u32, height: u32) -> Result<(u32, Frame), String> {
    let bad = |m: &str| Err(format!("frame slot: {m}"));
    if slot.len() < SLOT_HDR + FRAME_HDR {
        return bad("slot too small");
    }
    let mut hdr = [0u8; SLOT_HDR + FRAME_HDR];
    hdr.copy_from_slice(&slot[..SLOT_HDR + FRAME_HDR]);
    let w: Vec<u32> = words(&hdr).collect();
    if w[0] != MAGIC {
        return bad("magic");
    }
    let (seq, n_ops, n_tex, n_texels) = (w[1], w[2] as usize, w[3] as usize, w[4] as usize);
    if w[5..8].iter().any(|&x| x != 0) {
        return bad("reserved words");
    }
    let body = (n_ops as u64) * OP as u64 + (n_tex as u64) * 16 + (n_texels as u64) * 4;
    if body > (slot.len() - SLOT_HDR - FRAME_HDR) as u64 || n_ops == 0 || n_tex == 0 || n_texels == 0 {
        return bad("counts past the slot, or an empty binding");
    }
    let mut data = vec![0u8; body as usize];
    data.copy_from_slice(&slot[SLOT_HDR + FRAME_HDR..SLOT_HDR + FRAME_HDR + body as usize]);

    let f = &w[8..];
    let header = Header {
        width: f[0],
        height: f[1],
        pitch: f[2],
        tiles_x: f[3],
        tiles_y: f[4],
        op_count: f[5],
        wpt: f[6],
        tex_count: f[7],
        texel_words: f[8],
        _pad: [f[9], f[10], f[11]],
        clear: [f32::from_bits(f[12]), f32::from_bits(f[13]), f32::from_bits(f[14]), f32::from_bits(f[15])],
    };
    if header.width != width || header.height != height || header.pitch != width {
        return bad("not the size the broker gave the window");
    }
    if header._pad != [0; 3] {
        return bad("header padding");
    }
    let (ops_b, rest) = data.split_at(n_ops * OP);
    let (tex_b, texel_b) = rest.split_at(n_tex * 16);
    let ops = ops_b
        .chunks_exact(OP)
        .map(|c| {
            let v: Vec<u32> = words(c).collect();
            let f4 = |i: usize| [0, 1, 2, 3].map(|k| f32::from_bits(v[i * 4 + k]));
            Op { p0: f4(0), p1: f4(1), p2: f4(2), p3: f4(3), meta: [v[16], v[17], v[18], v[19]] }
        })
        .collect();
    let tex = tex_b.chunks_exact(16).map(|c| {
        let v: Vec<u32> = words(c).collect();
        [v[0], v[1], v[2], v[3]]
    }).collect();
    let texels = words(texel_b).collect();
    let (px_count, _) = checked_pixel_slot_bytes(width, height)
        .ok_or_else(|| "frame slot: surface dimensions overflow".to_string())?;
    let frame = Frame { header, ops, tex, texels, lut: lut() };
    frame.validate(px_count).map_err(|e| format!("frame slot: {e}"))?;
    Ok((seq, frame))
}

pub const PIXELS_MAGIC: u32 = u32::from_le_bytes(*b"FRP1");

/// Overflow-safe `(pixel_count, slot_byte_count)` for a `width` x `height` BGRA pixel slot.
pub(crate) fn checked_pixel_slot_bytes(width: u32, height: u32) -> Option<(usize, usize)> {
    let px = (width as usize).checked_mul(height as usize)?;
    let byte_len = SLOT_HDR.checked_add(px.checked_mul(4)?)?;
    Some((px, byte_len))
}

/// Bytes a pixel slot for a `width` x `height` window needs.
pub fn pixel_slot_bytes(width: u32, height: u32) -> usize {
    checked_pixel_slot_bytes(width, height)
        .map(|(_, b)| b)
        .unwrap_or(usize::MAX)
}

/// A rect of window pixels, `[x0, y0, x1, y1)`.
pub type Rect = [u32; 4];

/// Write a window's pixels (`width * height` words) into `slot`. Renderer side.
pub fn write_pixels(slot: &mut [u8], width: u32, height: u32, px: &[u32], seq: u32) -> Result<(), &'static str> {
    write_pixels_damage(slot, width, height, px, seq, None, None)
}

/// [`write_pixels`], copying only `copy` of `px` (the slot already holds
/// the rest of this drawing; `None` copies all) and telling the broker that
/// the drawing differs from the one sent before it (`seq - 1`) only inside
/// `damage` (`None`: anywhere). The slot always ends up holding the whole
/// drawing, so a broker that does not have `seq - 1` reads it all.
pub fn write_pixels_damage(
    slot: &mut [u8],
    width: u32,
    height: u32,
    px: &[u32],
    seq: u32,
    copy: Option<Rect>,
    damage: Option<Rect>,
) -> Result<(), &'static str> {
    let (n, total_bytes) =
        checked_pixel_slot_bytes(width, height).ok_or("pixels larger than the slot")?;
    if px.len() != n || total_bytes > slot.len() {
        return Err("pixels larger than the slot");
    }
    let fits = |r: &Rect| r[0] < r[2] && r[1] < r[3] && r[2] <= width && r[3] <= height;
    if copy.is_some_and(|r| !fits(&r)) || damage.is_some_and(|r| !fits(&r)) {
        return Err("rect outside the window");
    }
    let d = damage.unwrap_or([0; 4]);
    let hdr = [PIXELS_MAGIC, seq, width, height, d[0], d[1], d[2], d[3]];
    slot[..SLOT_HDR].copy_from_slice(&bytes_of(&hdr));
    let body = &mut slot[SLOT_HDR..SLOT_HDR + n * 4];
    match copy {
        None => body.copy_from_slice(&bytes_of(px)),
        Some(r) => {
            for y in r[1]..r[3] {
                let (a, b) = ((y * width + r[0]) as usize, (y * width + r[2]) as usize);
                body[a * 4..b * 4].copy_from_slice(&bytes_of(&px[a..b]));
            }
        }
    }
    Ok(())
}

/// A pixel slot's header, checked against the size the broker decided:
/// the sequence and the damage against `seq - 1` (`None`: the whole window).
pub fn pixel_header(slot: &[u8], width: u32, height: u32) -> Result<(u32, Option<Rect>), String> {
    let bad = |m: &str| Err(format!("pixel slot: {m}"));
    let Some((_, total_bytes)) = checked_pixel_slot_bytes(width, height) else {
        return bad("surface dimensions overflow");
    };
    if slot.len() < total_bytes {
        return bad("slot smaller than the window");
    }
    let w: Vec<u32> = words(&slot[..SLOT_HDR]).collect();
    if w[0] != PIXELS_MAGIC {
        return bad("magic");
    }
    if w[2] != width || w[3] != height {
        return bad("not the size the broker gave the window");
    }
    let d = [w[4], w[5], w[6], w[7]];
    if d == [0; 4] {
        return Ok((w[1], None));
    }
    if !(d[0] < d[2] && d[1] < d[3] && d[2] <= width && d[3] <= height) {
        return bad("damage rect");
    }
    Ok((w[1], Some(d)))
}

/// Copy `only` (`None`: all) of the window's pixels out of `slot` into
/// `dst` (`width * height` words). Broker side; check the header first
/// ([`pixel_header`]).
pub fn copy_pixels(slot: &[u8], width: u32, height: u32, dst: &mut [u32], only: Option<Rect>) -> Result<(), String> {
    let Some((n, total_bytes)) = checked_pixel_slot_bytes(width, height) else {
        return Err("pixel slot: wrong size".into());
    };
    if dst.len() != n || slot.len() < total_bytes {
        return Err("pixel slot: wrong size".into());
    }
    let r = only.unwrap_or([0, 0, width, height]);
    if !(r[0] <= r[2] && r[1] <= r[3] && r[2] <= width && r[3] <= height) {
        return Err("pixel slot: rect outside the window".into());
    }
    let body = &slot[SLOT_HDR..SLOT_HDR + n * 4];
    for y in r[1]..r[3] {
        let (a, b) = ((y * width + r[0]) as usize, (y * width + r[2]) as usize);
        for (d, c) in dst[a..b].iter_mut().zip(body[a * 4..b * 4].chunks_exact(4)) {
            *d = u32::from_le_bytes(c.try_into().unwrap());
        }
    }
    Ok(())
}

/// Copy a window's pixels out of `slot`. Broker side: read once, into broker
/// memory; the header must name the size the broker decided.
pub fn read_pixels(slot: &[u8], width: u32, height: u32) -> Result<(u32, Vec<u32>), String> {
    let (seq, _) = pixel_header(slot, width, height)?;
    let Some((n, _)) = checked_pixel_slot_bytes(width, height) else {
        return Err("pixel slot: surface dimensions overflow".into());
    };
    let mut px = vec![0u32; n];
    copy_pixels(slot, width, height, &mut px, None)?;
    Ok((seq, px))
}
