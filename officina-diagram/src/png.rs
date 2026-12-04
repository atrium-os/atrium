//! Feature-gated PNG export (`--features png`, `docs/spec/officina-diagram.md` §6.5).
//!
//! Rasterizes a page's [`DrawItem`] display list via `tiny-skia` and `ttf-parser`
//! onto a bounded `Pixmap` (`<= 8192×8192`), then encodes PNG chunks directly
//! with `miniz_oxide` + `officina_core::crc32::crc32`. Contains **zero** image
//! decoders: callers supply pre-decoded RGBA buffers for embedded images if needed.

use officina_core::crc32::crc32;
use officina_text::layout::{FixedFonts, Fonts};
use officina_text::paint::Item as TextPaintItem;
use tiny_skia::{
    Color as SkColor, FillRule as SkFillRule, GradientStop as SkStop, LineCap as SkCap,
    LineJoin as SkJoin, LinearGradient, Paint, PathBuilder, Pixmap, PixmapPaint, Point,
    RadialGradient, SpreadMode, Stroke, StrokeDash, Transform,
};

use crate::draw::{dash_lengths_pt, draw_page, DrawItem, DrawOptions, DrawPaint};
use crate::geom::{FillRule, PathStep};
use crate::model::{Diagram, LineCap, LineJoin, MediaId, Rgba};
use crate::units::PT_PER_IN;

/// Hard maximum raster dimension (pixels) per axis for low-level [`render_page_png`] (§6.5).
pub const MAX_PNG_DIM: u32 = 8_192;

/// Hard maximum raster dimension (pixels) per axis for high-DPI [`export_png_at_dpi`].
pub const MAX_EXPORT_PNG_DIM: u32 = 4_096;

/// Minimum clamped DPI for [`export_png_at_dpi`] and [`render_page_png_at_dpi`].
pub const MIN_EXPORT_DPI: f64 = 72.0;

/// Maximum clamped DPI for [`export_png_at_dpi`] and [`render_page_png_at_dpi`].
pub const MAX_EXPORT_DPI: f64 = 300.0;

/// High-DPI print-mode PNG export for `doc.pages[page_idx]`.
///
/// Clamps `dpi` to `72.0..=300.0` (defaulting non-finite `NaN` to `96.0`), renders
/// with `for_print: true` (suppressing review comment pins and cyan ruler guides),
/// and caps pixel width/height to [`MAX_EXPORT_PNG_DIM`] (`4_096 px`) so high-DPI
/// exports remain crisp and memory-safe.
pub fn export_png_at_dpi(doc: &Diagram, page_idx: usize, dpi: f64) -> Result<Vec<u8>, String> {
    let opts = DrawOptions {
        for_print: true,
        ..Default::default()
    };
    render_page_png_at_dpi(doc, page_idx, &FixedFonts, &opts, dpi, |_| None, |_| None)
}

/// High-DPI PNG export accepting caller-provided fonts, draw options, font bytes, and
/// pre-decoded RGBA media. Clamps `dpi` to `72.0..=300.0` and caps output pixel
/// dimensions to [`MAX_EXPORT_PNG_DIM`] (`4_096 px`).
pub fn render_page_png_at_dpi<'a>(
    doc: &Diagram,
    page_idx: usize,
    fonts: &dyn Fonts,
    opts: &DrawOptions,
    dpi: f64,
    font_bytes: impl Fn(u16) -> Option<&'a [u8]>,
    image_rgba: impl Fn(MediaId) -> Option<(u32, u32, &'a [u8])>,
) -> Result<Vec<u8>, String> {
    let clamped_dpi = if dpi.is_nan() {
        96.0
    } else {
        dpi.clamp(MIN_EXPORT_DPI, MAX_EXPORT_DPI)
    };
    render_page_png_bounded(
        doc,
        page_idx,
        fonts,
        opts,
        clamped_dpi,
        MAX_EXPORT_PNG_DIM,
        font_bytes,
        image_rgba,
    )
    .map_err(str::to_string)
}

/// Renders `doc.pages[page_idx]` to PNG bytes at `dpi` (e.g. 96.0 or 150.0).
///
/// - `font_bytes`: optional lookup returning TrueType/OpenType bytes for an
///   `officina_text` face id (`PinnedFonts::face_bytes`).
/// - `image_rgba`: optional lookup returning `(width, height, rgba8_bytes)` for
///   pre-decoded embedded media items.
pub fn render_page_png<'a>(
    doc: &Diagram,
    page_idx: usize,
    fonts: &dyn Fonts,
    opts: &DrawOptions,
    dpi: f64,
    font_bytes: impl Fn(u16) -> Option<&'a [u8]>,
    image_rgba: impl Fn(MediaId) -> Option<(u32, u32, &'a [u8])>,
) -> Result<Vec<u8>, &'static str> {
    let clamped_dpi = if dpi.is_finite() && dpi > 0.0 {
        dpi.clamp(18.0, 1200.0)
    } else {
        96.0
    };
    render_page_png_bounded(
        doc,
        page_idx,
        fonts,
        opts,
        clamped_dpi,
        MAX_PNG_DIM,
        font_bytes,
        image_rgba,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_page_png_bounded<'a>(
    doc: &Diagram,
    page_idx: usize,
    fonts: &dyn Fonts,
    opts: &DrawOptions,
    dpi: f64,
    max_dim: u32,
    font_bytes: impl Fn(u16) -> Option<&'a [u8]>,
    image_rgba: impl Fn(MediaId) -> Option<(u32, u32, &'a [u8])>,
) -> Result<Vec<u8>, &'static str> {
    let page = doc.pages.get(page_idx).ok_or("page index out of bounds")?;
    let page_w = if page.width_in.is_finite() && page.width_in > 0.0 {
        page.width_in.min(10_000.0)
    } else {
        11.0
    };
    let page_h = if page.height_in.is_finite() && page.height_in > 0.0 {
        page.height_in.min(10_000.0)
    } else {
        8.5
    };
    let scale = (dpi / PT_PER_IN) as f32;

    let raw_w = (page_w * dpi).ceil().max(1.0);
    let raw_h = (page_h * dpi).ceil().max(1.0);
    let max_axis = raw_w.max(raw_h);
    let clamp_factor = if max_axis > max_dim as f64 {
        max_dim as f64 / max_axis
    } else {
        1.0
    };
    let w_px = ((raw_w * clamp_factor).round() as u32).clamp(1, max_dim);
    let h_px = ((raw_h * clamp_factor).round() as u32).clamp(1, max_dim);
    let eff_scale = scale * clamp_factor as f32;

    let mut pixmap = Pixmap::new(w_px, h_px).ok_or("failed to allocate pixmap")?;
    let base_xf = Transform::from_scale(eff_scale, eff_scale);
    let items = draw_page(doc, page_idx, fonts, opts);

    let mut opacity_stack: Vec<f32> = vec![1.0];

    for item in &items {
        let cur_op = *opacity_stack.last().unwrap_or(&1.0);
        match item {
            DrawItem::PushGroup { opacity, .. } => {
                opacity_stack.push((cur_op * opacity.clamp(0.0, 1.0)).clamp(0.0, 1.0));
            }
            DrawItem::PopGroup => {
                if opacity_stack.len() > 1 {
                    opacity_stack.pop();
                }
            }
            DrawItem::Path { steps, fill_rule, fill, stroke, .. } => {
                let Some(path) = build_skia_path(steps) else { continue };
                if let Some(paint_spec) = fill {
                    if let Some(paint) = build_paint(paint_spec, cur_op) {
                        let rule = match fill_rule {
                            FillRule::EvenOdd => SkFillRule::EvenOdd,
                            FillRule::NonZero => SkFillRule::Winding,
                        };
                        pixmap.fill_path(&path, &paint, rule, base_xf, None);
                    }
                }
                if let Some(st) = stroke {
                    let mut paint = Paint::default();
                    paint.set_color(to_sk_color(st.color, cur_op));
                    paint.anti_alias = true;
                    let mut sk_st = Stroke {
                        width: st.width_pt as f32,
                        miter_limit: st.miter_limit as f32,
                        line_cap: match st.cap {
                            LineCap::Butt => SkCap::Butt,
                            LineCap::Round => SkCap::Round,
                            LineCap::Square => SkCap::Square,
                        },
                        line_join: match st.join {
                            LineJoin::Miter => SkJoin::Miter,
                            LineJoin::Round => SkJoin::Round,
                            LineJoin::Bevel => SkJoin::Bevel,
                        },
                        dash: None,
                    };
                    if let Some((lens, phase)) = dash_lengths_pt(&st.dash, st.width_pt) {
                        let f32_lens: Vec<f32> = lens.into_iter().map(|v| v.max(0.1) as f32).collect();
                        sk_st.dash = StrokeDash::new(f32_lens, phase as f32);
                    }
                    pixmap.stroke_path(&path, &paint, &sk_st, base_xf, None);
                }
            }
            DrawItem::Image { media, xf, w_pt, h_pt, .. } => {
                if let Some((iw, ih, rgba)) = image_rgba(*media) {
                    let expected = (iw as usize)
                        .checked_mul(ih as usize)
                        .and_then(|n| n.checked_mul(4));
                    if iw > 0 && ih > 0 && iw <= 16_384 && ih <= 16_384 && expected == Some(rgba.len()) {
                        if let Some(mut img_pm) = Pixmap::new(iw, ih) {
                            // Convert straight RGBA to premultiplied RGBA for tiny-skia.
                            let dst = img_pm.data_mut();
                            for (chunk_src, chunk_dst) in rgba.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                                let a = chunk_src[3] as u16;
                                chunk_dst[0] = ((chunk_src[0] as u16 * a + 127) / 255) as u8;
                                chunk_dst[1] = ((chunk_src[1] as u16 * a + 127) / 255) as u8;
                                chunk_dst[2] = ((chunk_src[2] as u16 * a + 127) / 255) as u8;
                                chunk_dst[3] = chunk_src[3];
                            }
                            let sx = (*w_pt as f32) / (iw as f32);
                            let sy = (*h_pt as f32) / (ih as f32);
                            let img_xf = Transform::from_row(
                                xf[0] as f32,
                                xf[1] as f32,
                                xf[2] as f32,
                                xf[3] as f32,
                                xf[4] as f32,
                                xf[5] as f32,
                            )
                            .pre_scale(sx, sy);
                            let total = base_xf.pre_concat(img_xf);
                            let pp = PixmapPaint {
                                opacity: cur_op,
                                ..PixmapPaint::default()
                            };
                            pixmap.draw_pixmap(0, 0, img_pm.as_ref(), &pp, total, None);
                        }
                    }
                }
            }
            DrawItem::Text { xf, items: titems, .. } => {
                let text_xf = Transform::from_row(
                    xf[0] as f32,
                    xf[1] as f32,
                    xf[2] as f32,
                    xf[3] as f32,
                    xf[4] as f32,
                    xf[5] as f32,
                );
                let total = base_xf.pre_concat(text_xf);
                for ti in titems {
                    match ti {
                        TextPaintItem::Rect { x, y, w, h, color } => {
                            let mut pb = PathBuilder::new();
                            if let Some(rect) = tiny_skia::Rect::from_xywh(
                                *x as f32,
                                *y as f32,
                                (*w as f32).max(1.0),
                                (*h as f32).max(1.0),
                            ) {
                                pb.push_rect(rect);
                                if let Some(path) = pb.finish() {
                                    let mut paint = Paint::default();
                                    paint.set_color(to_sk_color((*color << 8) | 0xFF, cur_op));
                                    pixmap.fill_path(&path, &paint, SkFillRule::Winding, total, None);
                                }
                            }
                        }
                        TextPaintItem::Glyphs(run) => {
                            let mut paint = Paint::default();
                            paint.set_color(to_sk_color((run.color << 8) | 0xFF, cur_op));
                            paint.anti_alias = true;
                            if let Some(bytes) = font_bytes(run.face) {
                                if let Ok(face) = ttf_parser::Face::parse(bytes, 0) {
                                    let upem = face.units_per_em().max(1) as f32;
                                    let gscale = (run.size as f32) / upem;
                                    for g in &run.glyphs {
                                        let mut builder = TtfPathBuilder(PathBuilder::new());
                                        if face.outline_glyph(ttf_parser::GlyphId(g.id), &mut builder).is_some() {
                                            if let Some(path) = builder.0.finish() {
                                                let gx = (run.x + g.x) as f32;
                                                let gy = (run.y + g.dy) as f32;
                                                let gxf = total
                                                    .pre_translate(gx, gy)
                                                    .pre_scale(gscale, -gscale);
                                                pixmap.fill_path(&path, &paint, SkFillRule::Winding, gxf, None);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    Ok(encode_rgba_png(w_px, h_px, pixmap.data()))
}

struct TtfPathBuilder(PathBuilder);

impl ttf_parser::OutlineBuilder for TtfPathBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.0.quad_to(x1, y1, x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.0.cubic_to(x1, y1, x2, y2, x, y);
    }
    fn close(&mut self) {
        self.0.close();
    }
}

fn build_skia_path(steps: &[PathStep]) -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    for &st in steps {
        match st {
            PathStep::MoveTo(x, y) => pb.move_to(x as f32, y as f32),
            PathStep::LineTo(x, y) => pb.line_to(x as f32, y as f32),
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                pb.cubic_to(x1 as f32, y1 as f32, x2 as f32, y2 as f32, x3 as f32, y3 as f32);
            }
            PathStep::Close => pb.close(),
        }
    }
    pb.finish()
}

fn build_paint(spec: &DrawPaint, opacity: f32) -> Option<Paint<'static>> {
    let mut paint = Paint { anti_alias: true, ..Paint::default() };
    match spec {
        DrawPaint::Solid(c) => {
            paint.set_color(to_sk_color(*c, opacity));
            Some(paint)
        }
        DrawPaint::Linear { stops, from, to } => {
            let sk_stops: Vec<SkStop> = stops
                .iter()
                .map(|&(p, c)| SkStop::new(p.clamp(0.0, 1.0), to_sk_color(c, opacity)))
                .collect();
            paint.shader = LinearGradient::new(
                Point::from_xy(from.0 as f32, from.1 as f32),
                Point::from_xy(to.0 as f32, to.1 as f32),
                sk_stops,
                SpreadMode::Pad,
                Transform::identity(),
            )?;
            Some(paint)
        }
        DrawPaint::Radial { stops, center, radius } => {
            let sk_stops: Vec<SkStop> = stops
                .iter()
                .map(|&(p, c)| SkStop::new(p.clamp(0.0, 1.0), to_sk_color(c, opacity)))
                .collect();
            let c = Point::from_xy(center.0 as f32, center.1 as f32);
            paint.shader = RadialGradient::new(
                c,
                c,
                (*radius as f32).max(0.5),
                sk_stops,
                SpreadMode::Pad,
                Transform::identity(),
            )?;
            Some(paint)
        }
    }
}

fn to_sk_color(c: Rgba, opacity: f32) -> SkColor {
    let r = ((c >> 24) & 0xFF) as f32 / 255.0;
    let g = ((c >> 16) & 0xFF) as f32 / 255.0;
    let b = ((c >> 8) & 0xFF) as f32 / 255.0;
    let a = ((c & 0xFF) as f32 / 255.0) * opacity.clamp(0.0, 1.0);
    SkColor::from_rgba(r, g, b, a).unwrap_or(SkColor::BLACK)
}

/// Encodes premultiplied RGBA8 pixels (`tiny_skia::Pixmap::data`) into a valid PNG byte stream
/// using `miniz_oxide` (zlib/DEFLATE) and `officina_core::crc32::crc32`.
fn encode_rgba_png(w: u32, h: u32, premul_rgba: &[u8]) -> Vec<u8> {
    let stride = (w as usize) * 4;
    let mut raw = Vec::with_capacity((stride + 1) * (h as usize));
    for y in 0..(h as usize) {
        raw.push(0u8); // Filter type 0 (None)
        let row = &premul_rgba[y * stride..(y + 1) * stride];
        for px in row.chunks_exact(4) {
            let a = px[3];
            if a == 0 || a == 255 {
                raw.extend_from_slice(px);
            } else {
                let af = a as f32 / 255.0;
                raw.push(((px[0] as f32 / af).round().clamp(0.0, 255.0)) as u8);
                raw.push(((px[1] as f32 / af).round().clamp(0.0, 255.0)) as u8);
                raw.push(((px[2] as f32 / af).round().clamp(0.0, 255.0)) as u8);
                raw.push(a);
            }
        }
    }
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);

    let mut out = Vec::with_capacity(64 + compressed.len());
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type RGBA
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // interlace
    write_png_chunk(&mut out, *b"IHDR", &ihdr);
    write_png_chunk(&mut out, *b"IDAT", &compressed);
    write_png_chunk(&mut out, *b"IEND", &[]);
    out
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let checksum = crc32(&out[start..]);
    out.extend_from_slice(&checksum.to_be_bytes());
}
