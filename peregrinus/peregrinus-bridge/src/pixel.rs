//! Pixel format conversion, >16 MiB horizontal band tiling, and 96 MiB texture budget.

use std::collections::HashMap;

use aqueduct::MAX_PAYLOAD;
use fresco_protocol::budget;
use peregrinus_wire::{PixelFormat, MAX_SURFACE_BYTES, MAX_SURFACE_DIM};

use crate::error::BridgeError;

/// Per-client Fresco Path A texture memory ceiling (96 MiB).
pub const MAX_TEXTURE_BYTES: u64 = budget::MAX_TEXTURE_BYTES;

/// Maximum pixel payload per horizontal band so both `upload_blob` and
/// `OP_SLOT_UPDATE_REGION` postcard envelopes stay strictly `<= MAX_PAYLOAD` (16 MiB).
pub const MAX_BAND_BYTES: usize = (MAX_PAYLOAD as usize) - 4096;

/// Per-client Path A texture byte accounting (`MAX_TEXTURE_BYTES = 96 MiB`).
#[derive(Debug, Default, Clone)]
pub struct TextureBudget {
    allocations: HashMap<(u32, u32), u64>,
    total_bytes: u64,
}

/// Pure accounting transition for [`TextureBudget::reserve`].
pub fn compute_budget_reserve(
    total_bytes: u64,
    old_bytes: u64,
    new_bytes: u64,
) -> Result<u64, BridgeError> {
    let without_old = total_bytes
        .checked_sub(old_bytes)
        .ok_or(BridgeError::Overflow("texture budget underflow"))?;
    let next_total = without_old
        .checked_add(new_bytes)
        .ok_or(BridgeError::Overflow("texture budget total"))?;
    if next_total > MAX_TEXTURE_BYTES {
        return Err(BridgeError::TextureBudgetExceeded {
            used: total_bytes,
            requested: new_bytes,
            limit: MAX_TEXTURE_BYTES,
        });
    }
    Ok(next_total)
}

impl TextureBudget {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn used_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Reserve `new_bytes` for `(window_id, slot_id)`, replacing any prior allocation
    /// for the same key. Fails closed if the total would exceed `MAX_TEXTURE_BYTES`.
    pub fn reserve(&mut self, window_id: u32, slot_id: u32, new_bytes: u64) -> Result<(), BridgeError> {
        let old = self.allocations.get(&(window_id, slot_id)).copied().unwrap_or(0);
        let next_total = compute_budget_reserve(self.total_bytes, old, new_bytes)?;
        if new_bytes == 0 {
            self.allocations.remove(&(window_id, slot_id));
        } else {
            self.allocations.insert((window_id, slot_id), new_bytes);
        }
        self.total_bytes = next_total;
        Ok(())
    }

    /// Release a single `(window_id, slot_id)` entry.
    pub fn release(&mut self, window_id: u32, slot_id: u32) {
        if let Some(old) = self.allocations.remove(&(window_id, slot_id)) {
            self.total_bytes = self.total_bytes.saturating_sub(old);
        }
    }

    /// Release all slots associated with `window_id`.
    pub fn release_window(&mut self, window_id: u32) {
        let keys: Vec<(u32, u32)> = self
            .allocations
            .keys()
            .copied()
            .filter(|(w, _)| *w == window_id)
            .collect();
        for (w, s) in keys {
            self.release(w, s);
        }
    }
}

/// Convert `width x height` pixels with row `stride` in `format` into tightly-packed RGBA8.
///
/// - `PixelFormat::Rgba8`: `[R, G, B, A]` copied directly.
/// - `PixelFormat::Bgra8`: `[B, G, R, A]` swizzled to `[R, G, B, A]`.
/// - `PixelFormat::Xrgb8`: little-endian `0xXXRRGGBB` (`[B, G, R, X]`) swizzled to `[R, G, B, 0xFF]`.
/// - `PixelFormat::Xbgr8`: `[R, G, B, X]` copied with opaque alpha `[R, G, B, 0xFF]`.
pub fn convert_to_rgba8(
    src: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    format: PixelFormat,
) -> Result<Vec<u8>, BridgeError> {
    if matches!(format, PixelFormat::R8) {
        return Err(BridgeError::Invalid(
            "convert_to_rgba8 does not accept PixelFormat::R8",
        ));
    }
    if width == 0 || width > MAX_SURFACE_DIM || height == 0 || height > MAX_SURFACE_DIM {
        return Err(BridgeError::Invalid("surface dimensions out of bounds"));
    }
    let row_bytes_u32 = width
        .checked_mul(4)
        .ok_or(BridgeError::Overflow("width * 4"))?;
    if stride < row_bytes_u32 || (stride % 4) != 0 {
        return Err(BridgeError::Invalid("invalid pixel stride"));
    }
    let required_src = usize::try_from(height)
        .ok()
        .and_then(|h| usize::try_from(stride).ok().and_then(|s| h.checked_mul(s)))
        .ok_or(BridgeError::Overflow("height * stride"))?;
    if required_src > MAX_SURFACE_BYTES {
        return Err(BridgeError::Invalid("surface exceeds MAX_SURFACE_BYTES"));
    }
    if src.len() < required_src {
        return Err(BridgeError::Invalid("source pixel buffer shorter than height * stride"));
    }

    let row_bytes = usize::try_from(row_bytes_u32).map_err(|_| BridgeError::Overflow("row_bytes"))?;
    let stride_usize = usize::try_from(stride).map_err(|_| BridgeError::Overflow("stride"))?;
    let out_len = usize::try_from(height)
        .ok()
        .and_then(|h| h.checked_mul(row_bytes))
        .ok_or(BridgeError::Overflow("out_len"))?;
    let mut out = vec![0u8; out_len];

    for y in 0..height as usize {
        let src_start = y
            .checked_mul(stride_usize)
            .ok_or(BridgeError::Overflow("src row offset"))?;
        let dst_start = y
            .checked_mul(row_bytes)
            .ok_or(BridgeError::Overflow("dst row offset"))?;
        let src_row = src
            .get(src_start..src_start + row_bytes)
            .ok_or(BridgeError::Invalid("src row out of bounds"))?;
        let dst_row = out
            .get_mut(dst_start..dst_start + row_bytes)
            .ok_or(BridgeError::Invalid("dst row out of bounds"))?;
        match format {
            PixelFormat::Rgba8 => dst_row.copy_from_slice(src_row),
            PixelFormat::Bgra8 => {
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
            PixelFormat::Xrgb8 => {
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 0xFF;
                }
            }
            PixelFormat::Xbgr8 => {
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 0xFF;
                }
            }
            PixelFormat::R8 => {
                return Err(BridgeError::Invalid(
                    "convert_to_rgba8 does not accept PixelFormat::R8",
                ));
            }
        }
    }
    Ok(out)
}

/// One horizontal tile band for a Fresco Path A texture slot (`<= MAX_BAND_BYTES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HorizontalBand {
    pub band_index: u32,
    pub y: u32,
    pub height: u32,
    pub byte_offset: usize,
    pub byte_len: usize,
}

/// Compute `(row_bytes, rows_per_band)` for [`plan_horizontal_bands`] without allocating.
pub fn compute_band_geometry(
    width: u32,
    height: u32,
    max_band_bytes: usize,
) -> Result<(usize, u32), BridgeError> {
    if width == 0 || width > MAX_SURFACE_DIM || height == 0 || height > MAX_SURFACE_DIM {
        return Err(BridgeError::Invalid("band surface dimensions out of bounds"));
    }
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or(BridgeError::Overflow("width * 4"))?;
    if row_bytes == 0 || row_bytes > max_band_bytes {
        return Err(BridgeError::Invalid("single row exceeds max_band_bytes"));
    }
    let max_rows_per_band = max_band_bytes / row_bytes;
    let rows_per_band = u32::try_from(max_rows_per_band.max(1)).unwrap_or(u32::MAX);
    Ok((row_bytes, rows_per_band))
}

/// Compute one horizontal band starting at row `y < height` without allocating.
pub fn compute_band_at(
    band_index: u32,
    y: u32,
    height: u32,
    row_bytes: usize,
    rows_per_band: u32,
) -> Result<HorizontalBand, BridgeError> {
    if y >= height || rows_per_band == 0 || row_bytes == 0 {
        return Err(BridgeError::Invalid("invalid band parameters"));
    }
    let band_h = (height - y).min(rows_per_band);
    let byte_offset = usize::try_from(y)
        .ok()
        .and_then(|yi| yi.checked_mul(row_bytes))
        .ok_or(BridgeError::Overflow("band byte_offset"))?;
    let byte_len = usize::try_from(band_h)
        .ok()
        .and_then(|bh| bh.checked_mul(row_bytes))
        .ok_or(BridgeError::Overflow("band byte_len"))?;
    Ok(HorizontalBand {
        band_index,
        y,
        height: band_h,
        byte_offset,
        byte_len,
    })
}

/// Partition a `width x height` RGBA8 surface into contiguous horizontal bands,
/// each strictly `<= max_band_bytes` (so every band fits within Aqueduct's 16 MiB
/// `MAX_PAYLOAD` for both `upload_blob` and `slot_update_region`).
pub fn plan_horizontal_bands(
    width: u32,
    height: u32,
    max_band_bytes: usize,
) -> Result<Vec<HorizontalBand>, BridgeError> {
    let (row_bytes, rows_per_band) = compute_band_geometry(width, height, max_band_bytes)?;

    let mut bands = Vec::new();
    let mut y = 0u32;
    let mut band_index = 0u32;
    while y < height {
        let band = compute_band_at(band_index, y, height, row_bytes, rows_per_band)?;
        let band_h = band.height;
        bands.push(band);
        y = y
            .checked_add(band_h)
            .ok_or(BridgeError::Overflow("band y"))?;
        band_index = band_index
            .checked_add(1)
            .ok_or(BridgeError::Overflow("band index"))?;
    }
    Ok(bands)
}

#[allow(clippy::too_many_arguments)]
fn extract_subrect_bpp(
    src: &[u8],
    width: u32,
    height: u32,
    bpp: usize,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
) -> Result<Vec<u8>, BridgeError> {
    if rw == 0 || rh == 0 {
        return Err(BridgeError::Invalid("empty sub-rectangle"));
    }
    let right = rx.checked_add(rw).ok_or(BridgeError::Overflow("rx + rw"))?;
    let bottom = ry.checked_add(rh).ok_or(BridgeError::Overflow("ry + rh"))?;
    if right > width || bottom > height {
        return Err(BridgeError::Invalid("sub-rectangle out of bounds"));
    }
    let full_stride = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(bpp))
        .ok_or(BridgeError::Overflow("width * bpp"))?;
    let expected_total = usize::try_from(height)
        .ok()
        .and_then(|h| h.checked_mul(full_stride))
        .ok_or(BridgeError::Overflow("full surface bytes"))?;
    if src.len() < expected_total {
        return Err(BridgeError::Invalid("pixel buffer shorter than width * height * bpp"));
    }

    let sub_row_bytes = usize::try_from(rw)
        .ok()
        .and_then(|w| w.checked_mul(bpp))
        .ok_or(BridgeError::Overflow("rw * bpp"))?;
    let sub_total = usize::try_from(rh)
        .ok()
        .and_then(|h| h.checked_mul(sub_row_bytes))
        .ok_or(BridgeError::Overflow("rh * rw * bpp"))?;
    let x_off = usize::try_from(rx)
        .ok()
        .and_then(|x| x.checked_mul(bpp))
        .ok_or(BridgeError::Overflow("rx * bpp"))?;

    let mut out = Vec::with_capacity(sub_total);
    for row in 0..rh as usize {
        let src_y = usize::try_from(ry)
            .ok()
            .and_then(|y| y.checked_add(row))
            .ok_or(BridgeError::Overflow("ry + row"))?;
        let start = src_y
            .checked_mul(full_stride)
            .and_then(|s| s.checked_add(x_off))
            .ok_or(BridgeError::Overflow("subrect start"))?;
        let end = start
            .checked_add(sub_row_bytes)
            .ok_or(BridgeError::Overflow("subrect end"))?;
        let slice = src
            .get(start..end)
            .ok_or(BridgeError::Invalid("subrect slice out of bounds"))?;
        out.extend_from_slice(slice);
    }
    Ok(out)
}

/// Extract a tightly-packed RGBA8 sub-rectangle `[rx, ry, rw, rh]` from a
/// full `width x height` RGBA8 buffer.
pub fn extract_subrect_rgba8(
    rgba: &[u8],
    width: u32,
    height: u32,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
) -> Result<Vec<u8>, BridgeError> {
    extract_subrect_bpp(rgba, width, height, 4, rx, ry, rw, rh)
}

/// Extract a tightly-packed R8 (1 B/px) sub-rectangle `[rx, ry, rw, rh]` from a
/// full `width x height` R8 buffer.
pub fn extract_subrect_r8(
    r8: &[u8],
    width: u32,
    height: u32,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
) -> Result<Vec<u8>, BridgeError> {
    extract_subrect_bpp(r8, width, height, 1, rx, ry, rw, rh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_geometry_and_pixel_conversion_enforce_bounds() {
        let mut b = TextureBudget::new();
        b.reserve(1, 0, MAX_TEXTURE_BYTES).unwrap();
        assert!(b.reserve(1, 1, 1).is_err());
        b.reserve(1, 0, 1024).unwrap();
        assert_eq!(b.used_bytes(), 1024);

        let bands = plan_horizontal_bands(4, 5, 32).unwrap();
        assert_eq!(bands.len(), 3);
        assert_eq!(bands[0].byte_len, 32);
        assert_eq!(bands[2].byte_len, 16);

        let bgra = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let rgba = convert_to_rgba8(&bgra, 2, 1, 8, PixelFormat::Bgra8).unwrap();
        assert_eq!(rgba, [0x33, 0x22, 0x11, 0x44, 0x77, 0x66, 0x55, 0x88]);
        let sub = extract_subrect_rgba8(&rgba, 2, 1, 1, 0, 1, 1).unwrap();
        assert_eq!(sub, [0x77, 0x66, 0x55, 0x88]);

        let xbgr = [0x10u8, 0x20, 0x30, 0x00, 0xAA, 0xBB, 0xCC, 0x55];
        let xbgr_rgba = convert_to_rgba8(&xbgr, 2, 1, 8, PixelFormat::Xbgr8).unwrap();
        assert_eq!(xbgr_rgba, [0x10, 0x20, 0x30, 0xFF, 0xAA, 0xBB, 0xCC, 0xFF]);

        // R8 is rejected by convert_to_rgba8 and handled at 1 B/px by extract_subrect_r8.
        assert!(convert_to_rgba8(&[0xAA; 16], 4, 1, 16, PixelFormat::R8).is_err());
        let r8: Vec<u8> = (0u8..15).collect(); // 5 x 3 odd-width surface
        let r8_sub = extract_subrect_r8(&r8, 5, 3, 1, 1, 3, 2).unwrap();
        assert_eq!(r8_sub, [6, 7, 8, 11, 12, 13]);
        assert!(extract_subrect_r8(&r8, 5, 3, 3, 1, 3, 2).is_err());
        assert!(extract_subrect_r8(&r8[..10], 5, 3, 0, 0, 1, 1).is_err());
    }
}
