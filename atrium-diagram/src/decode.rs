//! Out-of-process picture decoding and viewport-capped (`<= 4096x4096`) 256 MiB
//! LRU raster cache (`docs/spec/officina-diagram.md` §6.2 Rule 6).
//!
//! In shipped builds, raw image bytes are decoded exclusively through the
//! installed `officina_text::picture::decoder()` (`officina-convert pictures`
//! worker jail). Only with `--features local-decode` (tests/benchmarks) does
//! this module fall back to `navigator-image`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use officina_diagram::geom::{apply, invert, Affine2D};
use officina_diagram::model::{Diagram, MediaId};
pub use officina_text::picture::Pixels;
use pergola::geom::Rect;
use pergola::node::Image;

/// Shared decoded-picture LRU memory budget (256 MiB, §6.2 Rule 6).
pub const CACHE_BUDGET_BYTES: usize = 256 << 20;

/// Maximum pixel dimension per axis for a viewport-clipped rotated/cropped raster tile.
pub const MAX_RASTER_DIM: u32 = 4_096;

static CACHE_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Monotonic generation bumped whenever cached raster images are inserted or evicted.
pub fn cache_epoch() -> u64 {
    CACHE_EPOCH.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CacheKey {
    /// Raw decoded RGBA8 texture cached once per `(doc_key, media)` for native `Node::ImageXf` / `Node::Image`.
    Raw {
        doc_key: u64,
        media: MediaId,
    },
    /// Viewport-clipped CPU-resampled fallback tile for extreme out-of-range transforms.
    Tile {
        doc_key: u64,
        media: MediaId,
        w: u32,
        h: u32,
        clip_dx_q: i32,
        clip_dy_q: i32,
        w_pt_q: i32,
        h_pt_q: i32,
        xf_q: [i32; 4],
        crop_q: [i32; 4],
        alpha_q: u8,
    },
}

impl CacheKey {
    fn doc_key(&self) -> u64 {
        match *self {
            CacheKey::Raw { doc_key, .. } | CacheKey::Tile { doc_key, .. } => doc_key,
        }
    }
}

#[derive(Default)]
struct RasterCache {
    map: HashMap<CacheKey, (Option<Image>, usize, u64)>,
    bytes: usize,
    tick: u64,
}

impl RasterCache {
    fn get(&mut self, key: &CacheKey) -> Option<Option<Image>> {
        self.tick = self.tick.saturating_add(1);
        let tick = self.tick;
        self.map.get_mut(key).map(|entry| {
            entry.2 = tick;
            entry.0.clone()
        })
    }

    fn put(&mut self, key: CacheKey, image: Option<Image>) {
        let size = image.as_ref().map_or(0, |img| img.data().rgba.len());
        let mut evicted = false;
        while self.bytes.saturating_add(size) > CACHE_BUDGET_BYTES && !self.map.is_empty() {
            let oldest_key = self
                .map
                .iter()
                .min_by_key(|(_, entry)| entry.2)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest_key {
                if let Some(removed) = self.map.remove(&k) {
                    self.bytes = self.bytes.saturating_sub(removed.1);
                    evicted = true;
                }
            } else {
                break;
            }
        }
        self.tick = self.tick.saturating_add(1);
        if let Some(old) = self.map.insert(key, (image, size, self.tick)) {
            self.bytes = self.bytes.saturating_sub(old.1);
        }
        self.bytes = self.bytes.saturating_add(size);
        if evicted {
            CACHE_EPOCH.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn clear_doc(&mut self, doc_key: u64) {
        let mut removed = 0usize;
        self.map.retain(|k, v| {
            if k.doc_key() == doc_key {
                removed = removed.saturating_add(v.1);
                false
            } else {
                true
            }
        });
        self.bytes = self.bytes.saturating_sub(removed);
        if removed > 0 {
            CACHE_EPOCH.fetch_add(1, Ordering::Relaxed);
        }
    }
}

thread_local! {
    static CACHE: RefCell<RasterCache> = RefCell::new(RasterCache::default());
}

/// Drops cached decoded rasters belonging to `doc_key`.
pub fn clear_doc_cache(doc_key: u64) {
    CACHE.with(|c| c.borrow_mut().clear_doc(doc_key));
}

/// Decodes raw picture `bytes` to at most `w x h` px using the installed
/// out-of-process picture decoder (`officina-convert pictures`), or
/// `navigator-image` only when compiled with `--features local-decode`.
pub fn decode_picture(bytes: &[u8], w: u32, h: u32) -> Option<Pixels> {
    let tw = w.clamp(1, MAX_RASTER_DIM);
    let th = h.clamp(1, MAX_RASTER_DIM);
    if let Some(d) = officina_text::picture::decoder() {
        return d.decode(bytes, Some((tw, th)));
    }
    #[cfg(feature = "local-decode")]
    {
        use navigator_image::image::{decode_unaddressed, Ceilings};
        let px = decode_unaddressed(bytes, Ceilings { target: Some((tw, th)), ..Ceilings::default() }).ok()?;
        Some(Pixels { width: px.width, height: px.height, rgba: px.rgba })
    }
    #[cfg(not(feature = "local-decode"))]
    {
        let _ = (bytes, tw, th);
        None
    }
}

/// Reads the natural `(width, height)` of an image from its header.
pub fn natural_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if let Some(d) = officina_text::picture::decoder() {
        return d.size(bytes);
    }
    #[cfg(feature = "local-decode")]
    {
        navigator_image::image::natural_size(bytes).ok().map(|(_, w, h)| (w, h))
    }
    #[cfg(not(feature = "local-decode"))]
    {
        let _ = bytes;
        None
    }
}

/// Sniffs a supported picture MIME type from its magic header bytes.
pub fn sniff_picture_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"BM") {
        Some("image/bmp")
    } else if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        Some("image/tiff")
    } else {
        let head = std::str::from_utf8(&bytes[..bytes.len().min(512)]).ok()?;
        if head.contains("<svg") {
            Some("image/svg+xml")
        } else {
            None
        }
    }
}

/// Decodes and caches the raw RGBA8 [`Image`] for `(doc_key, media)` inside the
/// shared 256 MiB LRU cache (bounded to `<= 4096×4096` px) without any CPU
/// rotation or resampling. Reuses the same `Image` id across frames so Fresco
/// uploads the texture blob once and transforms it via `ATRIUM_CORE_TEXTURE_XF`.
pub fn decoded_image(doc: &Diagram, doc_key: u64, media: MediaId) -> Option<Image> {
    let key = CacheKey::Raw { doc_key, media };
    if let Some(cached) = CACHE.with(|c| c.borrow_mut().get(&key)) {
        return cached;
    }
    let item = doc.media(media)?;
    let (nat_w, nat_h) = if item.natural_w > 0 && item.natural_h > 0 {
        (item.natural_w, item.natural_h)
    } else {
        natural_size(&item.bytes).unwrap_or((2_048, 2_048))
    };
    let max_side = nat_w.max(nat_h).max(1);
    let (tw, th) = if max_side > MAX_RASTER_DIM {
        let scale = MAX_RASTER_DIM as f64 / max_side as f64;
        (
            ((nat_w as f64 * scale).round() as u32).clamp(1, MAX_RASTER_DIM),
            ((nat_h as f64 * scale).round() as u32).clamp(1, MAX_RASTER_DIM),
        )
    } else {
        (nat_w.clamp(1, MAX_RASTER_DIM), nat_h.clamp(1, MAX_RASTER_DIM))
    };

    let decoded = decode_picture(&item.bytes, tw, th);
    let img = decoded.and_then(|px| {
        if px.width == 0
            || px.height == 0
            || px.width > MAX_RASTER_DIM
            || px.height > MAX_RASTER_DIM
        {
            return None;
        }
        let expected = (px.width as usize)
            .checked_mul(px.height as usize)
            .and_then(|n| n.checked_mul(4))?;
        if px.rgba.len() != expected {
            return None;
        }
        Some(Image::new(px.width, px.height, px.rgba))
    });
    CACHE.with(|c| c.borrow_mut().put(key, img.clone()));
    img
}

/// Resolves a viewport-clipped, optionally rotated/cropped RGBA8 `Image` for a
/// `DrawItem::Image` (Rule 6: strictly bounded to `<= 4096x4096` px inside the
/// 256 MiB LRU cache). Returns `(screen_rect, Image)`.
#[allow(clippy::too_many_arguments)]
pub fn render_image_clipped(
    doc: &Diagram,
    doc_key: u64,
    media: MediaId,
    screen_xf: &Affine2D,
    w_pt: f64,
    h_pt: f64,
    crop: [f64; 4],
    viewport: Rect,
    opacity: f32,
) -> Option<(Rect, Image)> {
    let corners = [
        apply(screen_xf, 0.0, 0.0),
        apply(screen_xf, w_pt, 0.0),
        apply(screen_xf, w_pt, h_pt),
        apply(screen_xf, 0.0, h_pt),
    ];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }

    // Clip to visible viewport bounds so zoomed-in 800% images never allocate multi-GB tiles.
    let vx0 = viewport.x() as f64;
    let vy0 = viewport.y() as f64;
    let vx1 = (viewport.x() + viewport.w()) as f64;
    let vy1 = (viewport.y() + viewport.h()) as f64;
    let cx0 = min_x.max(vx0);
    let cy0 = min_y.max(vy0);
    let cx1 = max_x.min(vx1);
    let cy1 = max_y.min(vy1);
    if cx1 <= cx0 + 0.5 || cy1 <= cy0 + 0.5 {
        return None;
    }

    let out_w_f = (cx1 - cx0).ceil();
    let out_h_f = (cy1 - cy0).ceil();
    let cap_scale = if out_w_f.max(out_h_f) > MAX_RASTER_DIM as f64 {
        MAX_RASTER_DIM as f64 / out_w_f.max(out_h_f)
    } else {
        1.0
    };
    let out_w = ((out_w_f * cap_scale).round() as u32).clamp(1, MAX_RASTER_DIM);
    let out_h = ((out_h_f * cap_scale).round() as u32).clamp(1, MAX_RASTER_DIM);
    let dst_rect = Rect::new(cx0 as f32, cy0 as f32, (cx1 - cx0) as f32, (cy1 - cy0) as f32);
    let eff_alpha = opacity.clamp(0.0, 1.0);
    let alpha_q = (eff_alpha * 255.0).round().clamp(0.0, 255.0) as u8;

    let key = CacheKey::Tile {
        doc_key,
        media,
        w: out_w,
        h: out_h,
        clip_dx_q: ((cx0 - screen_xf[4]) * 100.0).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32,
        clip_dy_q: ((cy0 - screen_xf[5]) * 100.0).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32,
        w_pt_q: (w_pt * 100.0).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32,
        h_pt_q: (h_pt * 100.0).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32,
        xf_q: [
            (screen_xf[0] * 100.0).round() as i32,
            (screen_xf[1] * 100.0).round() as i32,
            (screen_xf[2] * 100.0).round() as i32,
            (screen_xf[3] * 100.0).round() as i32,
        ],
        crop_q: [
            (crop[0] * 1000.0).round() as i32,
            (crop[1] * 1000.0).round() as i32,
            (crop[2] * 1000.0).round() as i32,
            (crop[3] * 1000.0).round() as i32,
        ],
        alpha_q,
    };

    if let Some(cached) = CACHE.with(|c| c.borrow_mut().get(&key)) {
        return cached.map(|img| (dst_rect, img));
    }

    let item = doc.media(media)?;
    let decoded = decode_picture(&item.bytes, out_w, out_h)?;
    let img = resample_affine(
        &decoded,
        screen_xf,
        w_pt,
        h_pt,
        crop,
        cx0,
        cy0,
        cx1 - cx0,
        cy1 - cy0,
        out_w,
        out_h,
        eff_alpha,
    )?;
    CACHE.with(|c| c.borrow_mut().put(key, Some(img.clone())));
    Some((dst_rect, img))
}

#[allow(clippy::too_many_arguments)]
fn resample_affine(
    src: &Pixels,
    screen_xf: &Affine2D,
    w_pt: f64,
    h_pt: f64,
    crop: [f64; 4],
    clip_x: f64,
    clip_y: f64,
    clip_w: f64,
    clip_h: f64,
    out_w: u32,
    out_h: u32,
    opacity: f32,
) -> Option<Image> {
    if src.width == 0 || src.height == 0 || out_w == 0 || out_h == 0 {
        return None;
    }
    let expected = (src.width as usize)
        .checked_mul(src.height as usize)
        .and_then(|n| n.checked_mul(4))?;
    if src.rgba.len() != expected {
        return None;
    }
    let inv = invert(screen_xf)?;
    let out_len = (out_w as usize)
        .checked_mul(out_h as usize)
        .and_then(|n| n.checked_mul(4))?;
    let mut out = vec![0u8; out_len];

    let [cl, ct, cr, cb] = [
        crop[0].clamp(0.0, 0.9),
        crop[1].clamp(0.0, 0.9),
        crop[2].clamp(0.0, 0.9),
        crop[3].clamp(0.0, 0.9),
    ];
    let u_span = (1.0 - cl - cr).max(0.01);
    let v_span = (1.0 - ct - cb).max(0.01);
    let sw = src.width as f64;
    let sh = src.height as f64;
    let sw_i = src.width as usize;
    let sh_i = src.height as usize;
    let apply_alpha = opacity < 0.999;

    for py in 0..out_h {
        let sy = clip_y + (py as f64 + 0.5) * clip_h / out_h as f64;
        for px in 0..out_w {
            let sx = clip_x + (px as f64 + 0.5) * clip_w / out_w as f64;
            let (lx, ly) = apply(&inv, sx, sy);
            if lx < 0.0 || ly < 0.0 || lx > w_pt || ly > h_pt {
                continue;
            }
            let u = cl + (lx / w_pt.max(1e-6)) * u_span;
            let v = ct + (ly / h_pt.max(1e-6)) * v_span;
            let fx = (u * sw).clamp(0.0, (sw - 1.0).max(0.0)) as usize;
            let fy = (v * sh).clamp(0.0, (sh - 1.0).max(0.0)) as usize;
            let s_idx = (fy.min(sh_i - 1) * sw_i + fx.min(sw_i - 1)) * 4;
            let d_idx = (py as usize * out_w as usize + px as usize) * 4;
            if s_idx + 4 <= src.rgba.len() && d_idx + 4 <= out.len() {
                out[d_idx..d_idx + 4].copy_from_slice(&src.rgba[s_idx..s_idx + 4]);
                if apply_alpha {
                    out[d_idx + 3] = ((out[d_idx + 3] as f32) * opacity).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
    Some(Image::new(out_w, out_h, out))
}
