//! Text shaping + rasterization for Fresco.
//!
//! Single entry point: [`shape_and_rasterize`] takes a font, a string,
//! and a pixel size, returns a glyph atlas (RGBA8 texture pixels +
//! per-glyph quad rectangles) ready to upload via libfresco's
//! `cas_put_texture` and a per-glyph quad mesh.
//!
//! No GTK/Pango/Cairo/freetype dependencies — pure Rust:
//!   - **rustybuzz**: HarfBuzz reimplementation in Rust (shaping)
//!   - **swash**: pure-Rust glyph outlines + rasterizer
//!   - **ttf-parser**: font file parsing
//!
//! This is the "BSD-native, no Linux baggage" text stack.
//!
//! Phase 1 scope (this crate version):
//!   - Single line of LTR text in one font/size
//!   - Simple shelf-packed atlas (sufficient for short strings)
//!   - 8-bit alpha glyphs uploaded as RGBA (R=G=B=255, A=coverage),
//!     so a `material_textured` with white tint renders white text;
//!     tint with a color to recolor.
//!
//! Out of scope here (lands when needed):
//!   - Multi-line layout / paragraph wrapping
//!   - BiDi / RTL
//!   - Sub-pixel positioning
//!   - Font fallback chains
//!   - Color emoji (COLR/CPAL or CBDT)

use std::error::Error;
use std::fmt;

/// One glyph's quad: position in pixel-space relative to the text
/// origin (baseline at y=0) and UV rect in the atlas.
#[derive(Debug, Clone, Copy)]
pub struct GlyphQuad {
    /// Destination rectangle (pixel-space). dx0/dy0 = top-left,
    /// dx1/dy1 = bottom-right. dy points down (text baseline at 0,
    /// ascenders negative).
    pub dx0: f32, pub dy0: f32,
    pub dx1: f32, pub dy1: f32,
    /// UV in [0..1] sampling the atlas.
    pub u0: f32,  pub v0: f32,
    pub u1: f32,  pub v1: f32,
}

#[derive(Debug)]
pub struct GlyphAtlas {
    pub width: u32,
    pub height: u32,
    /// RGBA8, row-major, top-to-bottom. R/G/B = 255 everywhere; A is
    /// the glyph alpha coverage. Suitable for `cas_put_texture`.
    pub pixels: Vec<u8>,
    /// One quad per shaped glyph, in order.
    pub glyphs: Vec<GlyphQuad>,
    /// Total advance width of the shaped run, in pixels.
    pub advance: f32,
    /// Font ascent (above baseline, positive) in pixels at this size.
    pub ascent: f32,
    /// Font descent (below baseline, positive) in pixels at this size.
    pub descent: f32,
}

#[derive(Debug)]
pub enum TextError {
    FontParse(String),
    Empty,
    AtlasOverflow,
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TextError::FontParse(s) => write!(f, "font parse: {s}"),
            TextError::Empty        => write!(f, "empty input"),
            TextError::AtlasOverflow => write!(f, "atlas too small"),
        }
    }
}
impl Error for TextError {}

#[inline]
pub(crate) fn checked_font_scale(pixel_size: f32, units_per_em: i32) -> Option<f32> {
    if !pixel_size.is_finite() || pixel_size <= 0.0 || units_per_em <= 0 {
        return None;
    }
    Some(pixel_size / (units_per_em as f32))
}

#[inline]
pub(crate) fn checked_shelf_place(
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
    gw: u32,
    gh: u32,
    atlas_w: u32,
    atlas_h: u32,
) -> Option<(u32, u32, u32, u32, u32)> {
    let mut sx = shelf_x;
    let mut sy = shelf_y;
    let mut sh = shelf_h;
    let need_x = sx.checked_add(gw)?.checked_add(1)?;
    if need_x > atlas_w {
        sx = 1;
        sy = sy.checked_add(sh)?.checked_add(1)?;
        sh = 0;
        let wrap_x = sx.checked_add(gw)?.checked_add(1)?;
        if wrap_x > atlas_w {
            return None;
        }
    }
    let need_y = sy.checked_add(gh)?.checked_add(1)?;
    if need_y > atlas_h {
        return None;
    }
    let next_x = sx.checked_add(gw)?.checked_add(1)?;
    let next_h = sh.max(gh);
    Some((sx, sy, next_x, sy, next_h))
}

#[inline]
pub(crate) fn checked_quad_vertex_base(i: usize) -> Option<u16> {
    u16::try_from(i).ok()?.checked_mul(4)
}

/// Shape `text` with `font_data` at `pixel_size`, rasterize each glyph
/// into a packed atlas, and return the [GlyphAtlas].
pub fn shape_and_rasterize(
    font_data: &[u8],
    text: &str,
    pixel_size: f32,
    weight: f32,
) -> Result<GlyphAtlas, TextError> {
    if text.is_empty() {
        return Err(TextError::Empty);
    }

    // ── Shaping (rustybuzz) ──────────────────────────────────────
    let mut face = rustybuzz::Face::from_slice(font_data, 0)
        .ok_or_else(|| TextError::FontParse("rustybuzz: not a TTF/OTF".into()))?;
    // Set the weight axis for shaping advances. No-op on a static (non-variable)
    // font — set_variations just ignores an absent axis.
    face.set_variations(&[rustybuzz::Variation {
        tag: rustybuzz::ttf_parser::Tag::from_bytes(b"wght"),
        value: weight,
    }]);
    let Some(scale) = checked_font_scale(pixel_size, face.units_per_em()) else {
        return Err(TextError::FontParse("invalid font pixel size or units_per_em".into()));
    };

    let ascent  = face.ascender()  as f32 * scale;
    let descent = (-face.descender()) as f32 * scale;

    let mut buf = rustybuzz::UnicodeBuffer::new();
    buf.push_str(text);
    let glyph_buf = rustybuzz::shape(&face, &[], buf);

    // ── Rasterization (swash) ────────────────────────────────────
    let swash_font = swash::FontRef::from_index(font_data, 0)
        .ok_or_else(|| TextError::FontParse("swash: not a TTF/OTF".into()))?;
    let mut scaler_ctx = swash::scale::ScaleContext::new();
    let mut scaler = scaler_ctx
        .builder(swash_font)
        .size(pixel_size)
        .hint(true)
        .variations(&[("wght", weight)])
        .build();

    // ── Atlas: shelf-pack each rasterized glyph ──────────────────
    let atlas_w: u32 = 512;
    let atlas_h: u32 = 512;
    let mut pixels = vec![0u8; (atlas_w * atlas_h * 4) as usize];
    let mut shelf_x: u32 = 1;   // 1-px gutter to avoid bleed
    let mut shelf_y: u32 = 1;
    let mut shelf_h: u32 = 0;
    let mut quads: Vec<GlyphQuad> = Vec::with_capacity(glyph_buf.len());

    let infos = glyph_buf.glyph_infos();
    let positions = glyph_buf.glyph_positions();
    let mut pen_x: f32 = 0.0;

    for (info, pos) in infos.iter().zip(positions.iter()) {
        let gid = info.glyph_id;

        // Render glyph to alpha bitmap via swash.
        let img = swash::scale::Render::new(&[swash::scale::Source::Outline])
            .format(swash::zeno::Format::Alpha)
            .render(&mut scaler, swash::GlyphId::from(gid as u16));

        let (gw, gh, glyph_left, glyph_top) = match img.as_ref() {
            Some(img) => (
                img.placement.width,
                img.placement.height,
                img.placement.left,
                img.placement.top,
            ),
            None => (0, 0, 0, 0),
        };

        // Place in atlas (shelf-pack).
        if gw > 0 && gh > 0 {
            let Some((gx, gy, next_x, next_y, next_h)) =
                checked_shelf_place(shelf_x, shelf_y, shelf_h, gw, gh, atlas_w, atlas_h)
            else {
                return Err(TextError::AtlasOverflow);
            };
            shelf_x = gx;
            shelf_y = gy;
            shelf_h = next_h;

            let img = img.unwrap();
            // Copy alpha bitmap rows into atlas as RGBA (R=G=B=255).
            for row in 0..gh {
                for col in 0..gw {
                    let src = img.data[(row * gw + col) as usize];
                    let dst = ((shelf_y + row) * atlas_w + (shelf_x + col)) as usize * 4;
                    pixels[dst]     = 255;
                    pixels[dst + 1] = 255;
                    pixels[dst + 2] = 255;
                    pixels[dst + 3] = src;
                }
            }

            // Build the destination quad: glyph's pen position offset
            // by its bearing (left/top from swash placement).
            let dx0 = pen_x + glyph_left as f32 + (pos.x_offset as f32 * scale);
            let dy0 = -(glyph_top as f32) - (pos.y_offset as f32 * scale);
            let dx1 = dx0 + gw as f32;
            let dy1 = dy0 + gh as f32;

            let u0 = shelf_x as f32 / atlas_w as f32;
            let v0 = shelf_y as f32 / atlas_h as f32;
            let u1 = (shelf_x + gw) as f32 / atlas_w as f32;
            let v1 = (shelf_y + gh) as f32 / atlas_h as f32;

            quads.push(GlyphQuad { dx0, dy0, dx1, dy1, u0, v0, u1, v1 });
            shelf_x = next_x;
            shelf_y = next_y;
        }

        // Advance the pen using rustybuzz's shaped advance.
        pen_x += pos.x_advance as f32 * scale;
    }

    Ok(GlyphAtlas {
        width: atlas_w, height: atlas_h, pixels,
        glyphs: quads, advance: pen_x, ascent, descent,
    })
}

/// Convert the atlas's per-glyph quads into a single mesh that, when
/// rendered with a `material_textured` referencing the atlas, draws
/// the whole text run. Output is `(verts, indices)` ready to feed
/// into `blob::vertex_data` + `blob::index_data` + `blob::mesh`.
///
///   `pixel_to_unit` scales pixel-space coordinates to your scene
///   units. e.g. for a 1024-wide window where 1 unit = full width,
///   pixel_to_unit = 1.0/512 (so font_px directly = scene units).
///   `origin_x`/`origin_y` translate the run within scene space.
///
///   Vertex layout: POSITION f32x3 + UV f32x2 (stride 20). Use mesh
///   flags 0x0500 with this output.
pub fn build_text_mesh(
    atlas: &GlyphAtlas,
    pixel_to_unit: f32,
    origin_x: f32,
    origin_y: f32,
) -> (Vec<f32>, Vec<u16>) {
    let mut verts = Vec::with_capacity(atlas.glyphs.len() * 20);
    let mut idx   = Vec::with_capacity(atlas.glyphs.len() * 6);
    let s = pixel_to_unit;
    for (i, g) in atlas.glyphs.iter().enumerate() {
        let Some(base) = checked_quad_vertex_base(i) else {
            break;
        };
        let x0 = origin_x + g.dx0 * s;
        let x1 = origin_x + g.dx1 * s;
        // Flip y because text-pixel-space has y down, scene has y up.
        let y0 = origin_y - g.dy1 * s;
        let y1 = origin_y - g.dy0 * s;
        // bottom-left, bottom-right, top-right, top-left
        verts.extend_from_slice(&[
            x0, y0, 0.0, g.u0, g.v1,
            x1, y0, 0.0, g.u1, g.v1,
            x1, y1, 0.0, g.u1, g.v0,
            x0, y1, 0.0, g.u0, g.v0,
        ]);
        idx.extend_from_slice(&[base, base+1, base+2, base, base+2, base+3]);
    }
    (verts, idx)
}

impl GlyphAtlas {
    /// Extract the alpha channel as an R8 buffer for upload as
    /// `TextureFormat::R8Unorm`. The fragment shader multiplies this
    /// coverage against the run's color.
    pub fn r8_pixels(&self) -> Vec<u8> {
        let n = (self.width * self.height) as usize;
        let mut out = Vec::with_capacity(n);
        for px in self.pixels.chunks_exact(4) {
            out.push(px[3]);
        }
        out
    }

    /// Build a `GlyphRunParams` referencing an already-uploaded R8
    /// atlas slot. `(x, y)` is the run origin in window-pixel space
    /// with y at the text baseline (pixel-y grows downward).
    pub fn to_glyph_run(
        &self,
        x: f32,
        y: f32,
        color: [f32; 4],
        atlas_slot_id: u32,
    ) -> fresco_protocol::GlyphRunParams {
        let mut glyphs = Vec::with_capacity(self.glyphs.len());
        for q in &self.glyphs {
            let gw = (q.dx1 - q.dx0).max(0.0);
            let gh = (q.dy1 - q.dy0).max(0.0);
            let au = (q.u0 * self.width  as f32).round() as u32;
            let av = (q.v0 * self.height as f32).round() as u32;
            glyphs.push(fresco_protocol::GlyphInstance {
                dx: q.dx0,
                dy: 0.0,
                atlas_u: au,
                atlas_v: av,
                atlas_w: gw.round() as u32,
                atlas_h: gh.round() as u32,
                bearing_x: 0.0,
                bearing_y: -q.dy0,
            });
        }
        fresco_protocol::GlyphRunParams {
            x, y,
            atlas_slot_id,
            atlas_width:  self.width,
            atlas_height: self.height,
            r: color[0], g: color[1], b: color[2], a: color[3],
            glyphs,
        }
    }
}

#[cfg(test)]
mod w18_tests {
    use super::*;

    #[test]
    fn scale_shelf_and_mesh_helpers_reject_overflow_and_zero_units() {
        assert_eq!(checked_font_scale(16.0, 0), None);
        assert_eq!(checked_font_scale(16.0, -1), None);
        assert_eq!(checked_font_scale(f32::NAN, 1000), None);
        assert_eq!(checked_font_scale(0.0, 1000), None);
        assert!(checked_font_scale(16.0, 1000).is_some());

        assert_eq!(checked_shelf_place(u32::MAX, 1, 10, 8, 8, 512, 512), None);
        assert_eq!(checked_shelf_place(1, 1, 10, 600, 8, 512, 512), None);
        assert_eq!(checked_shelf_place(1, 1, 0, 10, 12, 512, 512), Some((1, 1, 12, 1, 12)));
        assert_eq!(checked_shelf_place(505, 1, 10, 10, 12, 512, 512), Some((1, 12, 12, 12, 12)));

        assert_eq!(checked_quad_vertex_base(16384), None);
        assert_eq!(checked_quad_vertex_base(16383), Some(65532));

        let big_atlas = GlyphAtlas {
            width: 512,
            height: 512,
            pixels: Vec::new(),
            glyphs: vec![
                GlyphQuad { dx0: 0.0, dy0: 0.0, dx1: 1.0, dy1: 1.0, u0: 0.0, v0: 0.0, u1: 1.0, v1: 1.0 };
                16385
            ],
            advance: 0.0,
            ascent: 0.0,
            descent: 0.0,
        };
        let (verts, idx) = build_text_mesh(&big_atlas, 1.0, 0.0, 0.0);
        assert_eq!(verts.len(), 16384 * 20);
        assert_eq!(idx.len(), 16384 * 6);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn checked_font_scale_rejects_invalid_and_div_zero() {
        let px: f32 = kani::any();
        let upem: i32 = kani::any();
        if let Some(s) = checked_font_scale(px, upem) {
            assert!(px.is_finite() && px > 0.0 && upem > 0);
            assert!(s >= 0.0);
        } else {
            assert!(!px.is_finite() || px <= 0.0 || upem <= 0);
        }
    }

    #[kani::proof]
    fn checked_shelf_place_stays_within_atlas() {
        let sx: u32 = kani::any();
        let sy: u32 = kani::any();
        let sh: u32 = kani::any();
        let gw: u32 = kani::any();
        let gh: u32 = kani::any();
        let aw: u32 = kani::any();
        let ah: u32 = kani::any();
        if let Some((gx, gy, nx, ny, nh)) = checked_shelf_place(sx, sy, sh, gw, gh, aw, ah) {
            assert_eq!(nx, gx + gw + 1);
            assert_eq!(ny, gy);
            assert!(nx <= aw);
            assert!(gy + gh + 1 <= ah);
            assert!(nh >= gh);
        }
    }

    #[kani::proof]
    fn checked_quad_vertex_base_never_overflows_u16() {
        let i: usize = kani::any();
        if let Some(base) = checked_quad_vertex_base(i) {
            assert!(i <= 16383);
            assert_eq!(base as usize, i * 4);
            assert!(base.checked_add(3).is_some());
        } else {
            assert!(i > 16383);
        }
    }
}
