//! Fresco-safe vector renderer and schema validator for `.odiagram` diagrams
//! embedded in `atrium-sheets` (`docs/spec/officina-diagram.md` §6.2, §7.2, §9 D6).
//!
//! Lowers `officina_diagram::draw::draw_page(..., for_print = true)` into
//! Pergola `Node::Fill` and `Node::Glyphs` primitives inside a `GridFloat`'s
//! local `(0..w, 0..h)` pixel box while enforcing Fresco's rendering limits:
//! - Every `FillParams.points` coordinate is shifted to a bounded local origin
//!   and normalized strictly within `±FILL_MAX_COORD` (`32,768.0`), carrying the
//!   local-to-float affine in `FillParams.transform` and checking `validate()`.
//! - Nested `PushGroup` opacities are tracked (capped at `MAX_GROUP_STACK`) and
//!   folded into leaf alpha (`0` isolation layers used, strictly `< ISOLATE_DEPTH = 4`
//!   so Fresco never drops a subtree).
//! - Rotated glyph runs guard `TURN_MIN_DET = 1/4096` and `TURN_MAX = 64.0`.
//! - Total emitted nodes per diagram are capped at `MAX_DIAGRAM_OPS`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use fresco_protocol::{FillPaint, FillParams, TextureXfParams, FILL_MAX_COORD};
use officina_diagram::draw::{dash_lengths_pt, draw_page, DrawItem, DrawOptions, DrawPaint};
use officina_diagram::geom::{apply, mul, Affine2D, FillRule, PathStep};
use officina_diagram::model::{
    Diagram, LineCap, LineJoin, Page, PageId, Rgba, ShapeId, ShapeKind, MAX_GROUP_DEPTH,
    MAX_INHERIT_DEPTH, MAX_SHAPES_PER_PAGE,
};
use officina_diagram::units::PT_PER_IN;
use officina_text::layout::PinnedFonts;
use officina_text::paint::Item as TextPaintItem;
use officina_text::picture::Decoder as PictureDecoder;
use pergola::geom::{Point, Rect};
use pergola::glyphs::Glyph as PGlyph;
use pergola::node::{Image, Node};
use pergola::shape::{Cap, Join, Paint, PathData, Shape as PShape, Stroke as PStroke};
use pergola::Color;
use pergola_document::Faces;

/// Maximum cached decoded textures kept in-process for sheet pictures & diagram media.
const MAX_IMAGE_CACHE_ENTRIES: usize = 64;
/// Maximum total bytes (decoded RGBA + source key bytes) kept in `IMAGE_CACHE`.
const MAX_IMAGE_CACHE_BYTES: usize = 64 << 20;

/// Safe local path coordinate ceiling (headroom under `FILL_MAX_COORD = 32,768.0`).
const SAFE_LOCAL_COORD: f64 = 30_000.0;
/// Minimum absolute determinant for `ATRIUM_TEXT_GLYPH_TURN`.
const TURN_MIN_DET: f32 = 1.0 / 4096.0;
/// Maximum entry magnitude for `ATRIUM_TEXT_GLYPH_TURN`.
const TURN_MAX: f32 = 64.0;
/// Maximum nested `PushGroup` frames tracked while flattening group opacity
/// (keeps Fresco isolation depth at 0, strictly below `ISOLATE_DEPTH = 4`).
const MAX_GROUP_STACK: usize = 64;
/// Maximum Pergola scene nodes emitted for one embedded diagram float.
pub const MAX_DIAGRAM_OPS: usize = 4_000;

fn walk_page_dag(
    page: &Page,
    sid: ShapeId,
    depth: usize,
    remaining: &mut usize,
) -> Result<(), String> {
    if depth > MAX_GROUP_DEPTH {
        return Ok(());
    }
    if *remaining == 0 {
        return Err("diagram exceeds the shape complexity limit".into());
    }
    *remaining -= 1;
    let Some(shape) = page.shape(sid) else { return Ok(()) };
    if shape.kind == ShapeKind::Group {
        for &cid in &shape.children {
            walk_page_dag(page, cid, depth + 1, remaining)?;
        }
    }
    Ok(())
}

fn check_single_page_dag(page: &Page, remaining: &mut usize) -> Result<(), String> {
    for &sid in &page.top_level {
        walk_page_dag(page, sid, 0, remaining)?;
    }
    Ok(())
}

/// Verifies that walking `page_idx` AND its entire cycle-guarded `back_page`
/// chain stays strictly within `MAX_SHAPES_PER_PAGE` total shape visits,
/// rejecting exponential `2^k` group-DAG bombs before `draw_page` runs.
pub(crate) fn verify_page_chain_dag_budget(doc: &Diagram, page_idx: usize) -> Result<(), String> {
    let Some(first) = doc.pages.get(page_idx) else {
        return Err(format!("diagram page index {page_idx} out of bounds"));
    };
    let mut remaining = MAX_SHAPES_PER_PAGE;
    let mut seen: HashSet<PageId> = HashSet::new();
    seen.insert(first.id);
    check_single_page_dag(first, &mut remaining)?;
    let mut next_back = first.back_page;
    for _ in 0..MAX_INHERIT_DEPTH {
        let Some(bp_id) = next_back else { break };
        if !seen.insert(bp_id) {
            break;
        }
        let Some(bp) = doc.page(bp_id) else { break };
        check_single_page_dag(bp, &mut remaining)?;
        next_back = bp.back_page;
    }
    Ok(())
}

struct SheetDiagramValidator;

impl officina_grid::diagram::DiagramValidator for SheetDiagramValidator {
    fn validate(&self, bytes: &[u8], page_index: u32) -> Result<(), String> {
        let mut lazy = officina_diagram::native::LazyDiagram::open(bytes.to_vec())
            .map_err(|e| e.to_string())?;
        let idx = page_index as usize;
        if idx >= lazy.page_count() {
            return Err(format!("diagram page index {page_index} out of bounds"));
        }
        let has_back = {
            let page = lazy.load_page(idx).map_err(|e| e.to_string())?;
            let mut remaining = MAX_SHAPES_PER_PAGE;
            check_single_page_dag(page, &mut remaining)?;
            page.back_page.is_some()
        };
        if has_back {
            let doc = officina_diagram::native::read_diagram(bytes).map_err(|e| e.to_string())?;
            verify_page_chain_dag_budget(&doc, idx)?;
        }
        Ok(())
    }
}

/// Installs the process-wide `officina-diagram` schema validator into
/// `officina-grid` so every embedded `.odiagram` is fully validated before
/// entering a workbook. Safe to call repeatedly.
pub fn ensure_validator_installed() {
    let _ = officina_grid::diagram::install_validator(Box::new(SheetDiagramValidator));
}

fn shared_fonts() -> Option<&'static PinnedFonts> {
    static FONTS: OnceLock<Option<PinnedFonts>> = OnceLock::new();
    FONTS.get_or_init(|| PinnedFonts::new().ok()).as_ref()
}

fn rgba(c: Rgba) -> Color {
    let to_lin = |v: u32| {
        let f = v as f32 / 255.0;
        if f <= 0.040_45 {
            f / 12.92
        } else {
            ((f + 0.055) / 1.055).powf(2.4)
        }
    };
    Color::rgba(
        to_lin((c >> 24) & 0xFF),
        to_lin((c >> 16) & 0xFF),
        to_lin((c >> 8) & 0xFF),
        (c & 0xFF) as f32 / 255.0,
    )
}

fn rgb(c: u32) -> Color {
    rgba((c << 8) | 0xFF)
}

/// Lowers `page_index` of an embedded `.odiagram` payload into Pergola vector
/// and native transformed-image nodes (`Node::Fill`, `Node::Glyphs`, `Node::Rect`,
/// `Node::Image`, `Node::ImageXf`) inside `(0..w, 0..h)` px.
pub fn diagram_nodes(
    bytes: &[u8],
    page_index: u32,
    w: f32,
    h: f32,
    theme: &pergola::theme::Semantic,
) -> Vec<Node> {
    diagram_nodes_with_decoder(
        bytes,
        page_index,
        w,
        h,
        theme,
        1.0,
        officina_text::picture::decoder(),
    )
}

/// Same as [`diagram_nodes`], with explicit effective scale and picture decoder
/// (used with `officina_text::picture::decoder()` in production and mock decoders
/// in headless tests).
pub fn diagram_nodes_with_decoder(
    bytes: &[u8],
    page_index: u32,
    w: f32,
    h: f32,
    theme: &pergola::theme::Semantic,
    eff_scale: f64,
    decoder: Option<&dyn PictureDecoder>,
) -> Vec<Node> {
    let mut out = Vec::new();
    if !w.is_finite() || !h.is_finite() || w < 2.0 || h < 2.0 {
        return out;
    }

    // Crisp outer frame and clean white paper backdrop matching Charts & Cameras.
    out.push(Node::Rect {
        rect: Rect::new(-1.0, -1.0, w + 2.0, h + 2.0),
        fill: theme.border_default(),
        radius: 0.0,
    });
    out.push(Node::Rect {
        rect: Rect::new(0.0, 0.0, w, h),
        fill: Color::rgba(1.0, 1.0, 1.0, 1.0),
        radius: 0.0,
    });

    let Ok(doc) = officina_diagram::native::read_diagram(bytes) else {
        emit_placeholder(&mut out, w, h);
        return out;
    };
    let idx = page_index as usize;
    let Some(page) = doc.pages.get(idx) else {
        emit_placeholder(&mut out, w, h);
        return out;
    };
    if verify_page_chain_dag_budget(&doc, idx).is_err() {
        emit_placeholder(&mut out, w, h);
        return out;
    }
    let Some(fonts) = shared_fonts() else {
        emit_placeholder(&mut out, w, h);
        return out;
    };

    let pg_w_pt = if page.width_in.is_finite() && page.width_in > 0.0 {
        (page.width_in * PT_PER_IN).clamp(1.0, 1_000_000.0)
    } else {
        11.0 * PT_PER_IN
    };
    let pg_h_pt = if page.height_in.is_finite() && page.height_in > 0.0 {
        (page.height_in * PT_PER_IN).clamp(1.0, 1_000_000.0)
    } else {
        8.5 * PT_PER_IN
    };

    let k = (f64::from(w) / pg_w_pt).min(f64::from(h) / pg_h_pt);
    if !k.is_finite() || k <= 0.0 {
        return out;
    }
    let ox = (f64::from(w) - pg_w_pt * k) * 0.5;
    let oy = (f64::from(h) - pg_h_pt * k) * 0.5;
    let base_xf: Affine2D = [k, 0.0, 0.0, k, ox, oy];
    let clip_rect = [0.0f32, 0.0, w, h];

    let opts = DrawOptions {
        for_print: true,
        include_background: true,
        page_fill: None,
    };
    let items = draw_page(&doc, idx, fonts, &opts);

    let mut faces: Option<Option<&Faces>> = None;
    let mut opacity_stack: Vec<f32> = Vec::with_capacity(8);
    opacity_stack.push(1.0);

    for item in &items {
        if out.len() >= MAX_DIAGRAM_OPS {
            break;
        }
        let eff_alpha = *opacity_stack.last().unwrap_or(&1.0);
        match item {
            DrawItem::PushGroup { opacity, .. } => {
                let op = if opacity.is_finite() { opacity.clamp(0.0, 1.0) } else { 1.0 };
                if opacity_stack.len() < MAX_GROUP_STACK {
                    opacity_stack.push((eff_alpha * op).clamp(0.0, 1.0));
                }
            }
            DrawItem::PopGroup => {
                if opacity_stack.len() > 1 {
                    opacity_stack.pop();
                }
            }
            DrawItem::Path { steps, fill_rule, fill, stroke, .. } => {
                if eff_alpha <= 0.0 || steps.is_empty() {
                    continue;
                }
                let Some(bbox) = steps_aabb(steps) else {
                    continue;
                };
                let span_x = bbox[2] - bbox[0];
                let span_y = bbox[3] - bbox[1];
                if span_x * k < 0.5 && span_y * k < 0.5 {
                    continue;
                }

                let origin_x = bbox[0];
                let origin_y = bbox[1];
                let local_max_span = span_x.abs().max(span_y.abs()).max(1.0);
                let local_scale = if local_max_span > SAFE_LOCAL_COORD {
                    SAFE_LOCAL_COORD / local_max_span
                } else {
                    1.0
                };

                let mut pd = PathData::new();
                for &st in steps {
                    let map_pt = |x: f64, y: f64| -> (f32, f32) {
                        let lx = ((x - origin_x) * local_scale).clamp(-SAFE_LOCAL_COORD, SAFE_LOCAL_COORD);
                        let ly = ((y - origin_y) * local_scale).clamp(-SAFE_LOCAL_COORD, SAFE_LOCAL_COORD);
                        (lx as f32, ly as f32)
                    };
                    pd = match st {
                        PathStep::MoveTo(x, y) if x.is_finite() && y.is_finite() => {
                            let (a, b) = map_pt(x, y);
                            pd.move_to(a, b)
                        }
                        PathStep::LineTo(x, y) if x.is_finite() && y.is_finite() => {
                            let (a, b) = map_pt(x, y);
                            pd.line_to(a, b)
                        }
                        PathStep::CubicTo(x1, y1, x2, y2, x3, y3)
                            if [x1, y1, x2, y2, x3, y3].into_iter().all(f64::is_finite) =>
                        {
                            let (a, b) = map_pt(x1, y1);
                            let (c, d) = map_pt(x2, y2);
                            let (e, f) = map_pt(x3, y3);
                            pd.cubic_to(a, b, c, d, e, f)
                        }
                        PathStep::Close => pd.close(),
                        _ => pd,
                    };
                }

                let s_eff = k / local_scale;
                let tx = ox + origin_x * k;
                let ty = oy + origin_y * k;
                let affine: [f32; 6] = [s_eff as f32, 0.0, 0.0, s_eff as f32, tx as f32, ty as f32];
                if !affine.iter().all(|v| v.is_finite()) {
                    continue;
                }

                let mut sh = PShape::new(pd).transform(affine).opacity(eff_alpha);
                if *fill_rule == FillRule::EvenOdd {
                    sh = sh.even_odd();
                }
                if let Some(fp) = fill {
                    if let Some(p) = convert_paint(fp, origin_x, origin_y, local_scale) {
                        sh = sh.fill(p);
                    }
                }
                if let Some(st) = stroke {
                    if st.width_pt.is_finite() && st.width_pt > 0.0 {
                        let min_local_w = (0.75 / s_eff.max(1e-6)).max(0.05);
                        let w_local = (st.width_pt * local_scale).max(min_local_w) as f32;
                        let mut pst = PStroke::new(Paint::Solid(rgba(st.color)), w_local);
                        pst.cap = match st.cap {
                            LineCap::Butt => Cap::Butt,
                            LineCap::Round => Cap::Round,
                            LineCap::Square => Cap::Square,
                        };
                        pst.join = match st.join {
                            LineJoin::Miter => Join::Miter,
                            LineJoin::Round => Join::Round,
                            LineJoin::Bevel => Join::Bevel,
                        };
                        pst.miter_limit = if st.miter_limit.is_finite() {
                            st.miter_limit.clamp(1.0, 32.0) as f32
                        } else {
                            4.0
                        };
                        if let Some((lens, phase)) = dash_lengths_pt(&st.dash, st.width_pt) {
                            let scaled: Vec<f32> = lens
                                .into_iter()
                                .filter(|v| v.is_finite() && *v > 0.0)
                                .map(|v| ((v * local_scale) as f32).max(0.1))
                                .collect();
                            if !scaled.is_empty() {
                                let ph = if phase.is_finite() { (phase * local_scale) as f32 } else { 0.0 };
                                pst.dash = Some((scaled, ph));
                            }
                        }
                        sh = sh.stroke(pst);
                    }
                }

                for mut fp in sh.fills() {
                    if out.len() >= MAX_DIAGRAM_OPS {
                        break;
                    }
                    fp.clip = Some(clip_rect);
                    if normalize_fill_bounds(&mut fp) && fp.validate().is_ok() {
                        out.push(Node::Fill(Arc::new(fp)));
                    }
                }
            }
            DrawItem::Image { media, xf, w_pt, h_pt, crop, .. } => {
                let m = mul(&base_xf, xf);
                let uv_rect = diagram_crop_to_uv(*crop);
                match plan_image_emit(
                    &m,
                    *w_pt,
                    *h_pt,
                    uv_rect,
                    eff_alpha,
                    Some(clip_rect),
                    eff_scale,
                ) {
                    ImageEmitPlan::Skip => {}
                    ImageEmitPlan::Plain { rect, w_screen, h_screen } => {
                        let decoded = doc
                            .media(*media)
                            .filter(|mi| !mi.bytes.is_empty())
                            .and_then(|mi| {
                                let (rw, rh) = req_decode_dims(
                                    w_screen,
                                    h_screen,
                                    TextureXfParams::FULL_UV,
                                    eff_scale,
                                );
                                decode_cached_image(
                                    &mi.bytes,
                                    mi.natural_w,
                                    mi.natural_h,
                                    rw,
                                    rh,
                                    decoder,
                                )
                            });
                        match decoded {
                            Some(image) => out.push(Node::Image { rect, image }),
                            None => out.push(Node::Rect {
                                rect,
                                fill: Color::rgba(0.85, 0.86, 0.88, 1.0),
                                radius: 0.0,
                            }),
                        }
                    }
                    ImageEmitPlan::TextureXf {
                        transform,
                        w: w_out,
                        h: h_out,
                        uv_rect: uv,
                        opacity: op,
                        clip,
                        bounds_rect,
                        w_screen,
                        h_screen,
                    } => {
                        let decoded = doc
                            .media(*media)
                            .filter(|mi| !mi.bytes.is_empty())
                            .and_then(|mi| {
                                let (rw, rh) = req_decode_dims(w_screen, h_screen, uv, eff_scale);
                                decode_cached_image(
                                    &mi.bytes,
                                    mi.natural_w,
                                    mi.natural_h,
                                    rw,
                                    rh,
                                    decoder,
                                )
                            });
                        match decoded {
                            Some(image) => out.push(Node::ImageXf {
                                image,
                                transform,
                                w: w_out,
                                h: h_out,
                                uv_rect: uv,
                                opacity: op,
                                clip,
                            }),
                            None => out.push(Node::Rect {
                                rect: bounds_rect,
                                fill: Color::rgba(0.85, 0.86, 0.88, op),
                                radius: 0.0,
                            }),
                        }
                    }
                    ImageEmitPlan::FallbackPlain {
                        rect,
                        w_screen,
                        h_screen,
                        opacity: op,
                    } => {
                        let decoded = doc
                            .media(*media)
                            .filter(|mi| !mi.bytes.is_empty())
                            .and_then(|mi| {
                                let (rw, rh) =
                                    req_decode_dims(w_screen, h_screen, uv_rect, eff_scale);
                                decode_cached_image(
                                    &mi.bytes,
                                    mi.natural_w,
                                    mi.natural_h,
                                    rw,
                                    rh,
                                    decoder,
                                )
                            });
                        match decoded {
                            Some(image) => out.push(Node::Image { rect, image }),
                            None => out.push(Node::Rect {
                                rect,
                                fill: Color::rgba(0.85, 0.86, 0.88, op),
                                radius: 0.0,
                            }),
                        }
                    }
                }
            }
            DrawItem::Text { xf, items: titems, .. } => {
                if eff_alpha <= 0.0 || titems.is_empty() || !xf.iter().all(|v| v.is_finite()) {
                    continue;
                }
                let m = mul(&base_xf, xf);
                if !m.iter().all(|v| v.is_finite()) {
                    continue;
                }
                let s = m[0].hypot(m[1]);
                let det = m[0] * m[3] - m[1] * m[2];
                if !s.is_finite() || s <= 0.0 {
                    continue;
                }
                let turned = det > 0.0 && (m[1].abs() > 1e-9 || m[0] < 0.0);
                let turn = if turned {
                    let t = [
                        (m[0] / s) as f32,
                        (m[1] / s) as f32,
                        (m[2] / s) as f32,
                        (m[3] / s) as f32,
                    ];
                    let t_det = t[0] * t[3] - t[1] * t[2];
                    if t.iter().all(|v| v.is_finite() && v.abs() <= TURN_MAX)
                        && t_det.abs() >= TURN_MIN_DET
                    {
                        Some(t)
                    } else {
                        None
                    }
                } else {
                    None
                };

                for ti in titems {
                    if out.len() >= MAX_DIAGRAM_OPS {
                        break;
                    }
                    match ti {
                        TextPaintItem::Glyphs(r) => {
                            let sz_px = (r.size as f64 * s) as f32;
                            if !sz_px.is_finite() || sz_px < 1.5 {
                                continue;
                            }
                            let (gx, gy) = apply(&m, r.x as f64, r.y as f64);
                            if !gx.is_finite() || !gy.is_finite() {
                                continue;
                            }
                            let face_opt = (*faces.get_or_insert_with(|| Faces::shared().ok()))
                                .and_then(|fs| fs.get(r.face as usize));
                            let Some(face) = face_opt else { continue };
                            let run: Vec<PGlyph> = r
                                .glyphs
                                .iter()
                                .map(|g| PGlyph {
                                    id: g.id,
                                    dx: (g.x as f64 * s) as f32,
                                    dy: (g.dy as f64 * s) as f32,
                                })
                                .collect();
                            let mut col = rgb(r.color);
                            col.a *= eff_alpha;
                            out.push(Node::Glyphs {
                                origin: Point::new(gx as f32, gy as f32),
                                face: face.clone(),
                                size: sz_px,
                                color: col,
                                glyphs: Arc::from(run),
                                turn,
                            });
                        }
                        TextPaintItem::Rect { x, y, w: rw, h: rh, color } => {
                            let mut col = rgb(*color);
                            col.a *= eff_alpha;
                            if turn.is_some() {
                                let pts = [
                                    apply(&m, *x as f64, *y as f64),
                                    apply(&m, (*x + *rw) as f64, *y as f64),
                                    apply(&m, (*x + *rw) as f64, (*y + *rh) as f64),
                                    apply(&m, *x as f64, (*y + *rh) as f64),
                                ];
                                let (ox0, oy0) = pts[0];
                                let p = PathData::new()
                                    .move_to(0.0, 0.0)
                                    .line_to((pts[1].0 - ox0) as f32, (pts[1].1 - oy0) as f32)
                                    .line_to((pts[2].0 - ox0) as f32, (pts[2].1 - oy0) as f32)
                                    .line_to((pts[3].0 - ox0) as f32, (pts[3].1 - oy0) as f32)
                                    .close();
                                for mut fp in PShape::new(p)
                                    .fill(Paint::Solid(col))
                                    .transform([1.0, 0.0, 0.0, 1.0, ox0 as f32, oy0 as f32])
                                    .fills()
                                {
                                    if out.len() >= MAX_DIAGRAM_OPS {
                                        break;
                                    }
                                    fp.clip = Some(clip_rect);
                                    if normalize_fill_bounds(&mut fp) && fp.validate().is_ok() {
                                        out.push(Node::Fill(Arc::new(fp)));
                                    }
                                }
                            } else {
                                let (px, py) = apply(&m, *x as f64, *y as f64);
                                if px.is_finite() && py.is_finite() {
                                    out.push(Node::Rect {
                                        rect: Rect::new(
                                            px as f32,
                                            py as f32,
                                            ((*rw as f64 * s) as f32).max(1.0),
                                            ((*rh as f64 * s) as f32).max(1.0),
                                        ),
                                        fill: col,
                                        radius: 0.0,
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    out
}

fn emit_placeholder(out: &mut Vec<Node>, w: f32, h: f32) {
    let pd = PathData::new()
        .move_to(0.0, 0.0)
        .line_to(w, 0.0)
        .line_to(w, h)
        .line_to(0.0, h)
        .close();
    let mut pst = PStroke::new(Paint::Solid(rgb(0x9AA5B1)), 1.0);
    pst.dash = Some((vec![4.0, 3.0], 0.0));
    let sh = PShape::new(pd).fill(Paint::Solid(rgb(0xF5F7FA))).stroke(pst);
    for mut fp in sh.fills() {
        if normalize_fill_bounds(&mut fp) && fp.validate().is_ok() {
            out.push(Node::Fill(Arc::new(fp)));
        }
    }
}

fn convert_paint(p: &DrawPaint, origin_x: f64, origin_y: f64, local_scale: f64) -> Option<Paint> {
    let map_pt = |x: f64, y: f64| {
        Point::new(
            ((x - origin_x) * local_scale).clamp(-SAFE_LOCAL_COORD, SAFE_LOCAL_COORD) as f32,
            ((y - origin_y) * local_scale).clamp(-SAFE_LOCAL_COORD, SAFE_LOCAL_COORD) as f32,
        )
    };
    Some(match p {
        DrawPaint::Solid(c) => Paint::Solid(rgba(*c)),
        DrawPaint::Linear { stops, from, to } => {
            let st: Vec<(f32, Color)> = stops.iter().take(16).map(|&(o, c)| (o, rgba(c))).collect();
            if st.is_empty() {
                return None;
            }
            Paint::Linear { from: map_pt(from.0, from.1), to: map_pt(to.0, to.1), stops: st }
        }
        DrawPaint::Radial { stops, center, radius } => {
            let st: Vec<(f32, Color)> = stops.iter().take(16).map(|&(o, c)| (o, rgba(c))).collect();
            if st.is_empty() {
                return None;
            }
            Paint::Radial {
                center: map_pt(center.0, center.1),
                radius: ((*radius * local_scale) as f32).clamp(0.5, SAFE_LOCAL_COORD as f32),
                stops: st,
            }
        }
    })
}

fn steps_aabb(steps: &[PathStep]) -> Option<[f64; 4]> {
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    let mut push = |x: f64, y: f64| {
        if x.is_finite() && y.is_finite() {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    };
    for &st in steps {
        match st {
            PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) => push(x, y),
            PathStep::CubicTo(a, b, c, d, e, f) => {
                push(a, b);
                push(c, d);
                push(e, f);
            }
            PathStep::Close => {}
        }
    }
    (x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()).then_some([x0, y0, x1, y1])
}

/// Ensures every coordinate in `fp.points` satisfies `|coord| <= FILL_MAX_COORD`,
/// absorbing any scale adjustment into `fp.transform` and gradient coordinates.
fn normalize_fill_bounds(fp: &mut FillParams) -> bool {
    if fp.points.is_empty() || fp.verbs.is_empty() {
        return false;
    }
    let mut max_abs = 0.0f32;
    for &[x, y] in &fp.points {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        max_abs = max_abs.max(x.abs()).max(y.abs());
    }
    if max_abs > FILL_MAX_COORD - 1.0 {
        let factor = (SAFE_LOCAL_COORD as f32) / max_abs;
        let inv = 1.0 / factor;
        for pt in &mut fp.points {
            pt[0] *= factor;
            pt[1] *= factor;
        }
        fp.transform[0] *= inv;
        fp.transform[1] *= inv;
        fp.transform[2] *= inv;
        fp.transform[3] *= inv;
        match &mut fp.paint {
            FillPaint::Solid { .. } => {}
            FillPaint::Linear { x0, y0, x1, y1, .. } => {
                *x0 *= factor;
                *y0 *= factor;
                *x1 *= factor;
                *y1 *= factor;
            }
            FillPaint::Radial { cx, cy, radius, .. } => {
                *cx *= factor;
                *cy *= factor;
                *radius *= factor;
            }
        }
    }
    fp.transform.iter().all(|v| v.is_finite())
}

struct CachedImage {
    raw: Arc<[u8]>,
    image: Image,
    bytes: usize,
    used: u64,
}

#[derive(Default)]
struct ImageCache {
    entries: HashMap<(u64, usize, u32, u32), CachedImage>,
    bytes: usize,
    tick: u64,
}

thread_local! {
    static IMAGE_CACHE: RefCell<ImageCache> = RefCell::new(ImageCache::default());
}

fn bucket_dim(v: f64) -> u32 {
    let clamped = if v.is_finite() { v.ceil().clamp(1.0, 4096.0) as u32 } else { 64 };
    clamped.div_ceil(64).saturating_mul(64).min(4096)
}

fn req_decode_dims(w_screen: f64, h_screen: f64, uv_rect: [f32; 4], eff_scale: f64) -> (f64, f64) {
    let scale = if eff_scale.is_finite() && eff_scale > 0.0 { eff_scale.max(2.0) } else { 2.0 };
    let vw = f64::from(uv_rect[2] - uv_rect[0]).max(0.01);
    let vh = f64::from(uv_rect[3] - uv_rect[1]).max(0.01);
    (
        (w_screen * scale / vw).min(4096.0),
        (h_screen * scale / vh).min(4096.0),
    )
}

fn decode_cached_image(
    bytes: &[u8],
    natural_w: u32,
    natural_h: u32,
    req_w: f64,
    req_h: f64,
    decoder: Option<&dyn PictureDecoder>,
) -> Option<Image> {
    use std::hash::{Hash, Hasher};
    if bytes.is_empty() {
        return None;
    }
    let dec = decoder?;
    let bw = bucket_dim(req_w);
    let bh = bucket_dim(req_h);
    let tw = if natural_w > 0 { bw.min(natural_w.max(1)) } else { bw }.max(1);
    let th = if natural_h > 0 { bh.min(natural_h.max(1)) } else { bh }.max(1);

    let mut hs = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hs);
    let key = (hs.finish(), bytes.len(), tw, th);

    let cached = IMAGE_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.tick = c.tick.saturating_add(1);
        let tick = c.tick;
        if let Some(entry) = c.entries.get_mut(&key) {
            if entry.raw.as_ref() == bytes {
                entry.used = tick;
                return Some(entry.image.clone());
            }
        }
        None
    });
    if cached.is_some() {
        return cached;
    }

    let px = dec.decode(bytes, Some((tw, th)))?;
    let expected = (px.width as usize)
        .checked_mul(px.height as usize)
        .and_then(|n| n.checked_mul(4))?;
    if px.width == 0 || px.height == 0 || px.rgba.len() != expected {
        return None;
    }
    let image = Image::new(px.width, px.height, px.rgba);
    let entry_bytes = image.data().rgba.len().saturating_add(bytes.len());

    IMAGE_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.tick = c.tick.saturating_add(1);
        let tick = c.tick;
        if let Some(old) = c.entries.remove(&key) {
            c.bytes = c.bytes.saturating_sub(old.bytes);
        }
        while !c.entries.is_empty()
            && (c.entries.len() >= MAX_IMAGE_CACHE_ENTRIES
                || c.bytes.saturating_add(entry_bytes) > MAX_IMAGE_CACHE_BYTES)
        {
            let oldest = c.entries.iter().min_by_key(|(_, e)| e.used).map(|(&k, _)| k);
            if let Some(old_k) = oldest {
                if let Some(e) = c.entries.remove(&old_k) {
                    c.bytes = c.bytes.saturating_sub(e.bytes);
                }
            } else {
                break;
            }
        }
        if entry_bytes <= MAX_IMAGE_CACHE_BYTES {
            c.bytes = c.bytes.saturating_add(entry_bytes);
            c.entries.insert(
                key,
                CachedImage {
                    raw: Arc::from(bytes),
                    image: image.clone(),
                    bytes: entry_bytes,
                    used: tick,
                },
            );
        }
    });
    Some(image)
}

fn diagram_crop_to_uv(crop: [f64; 4]) -> [f32; 4] {
    let cl = if crop[0].is_finite() { crop[0].clamp(0.0, 0.99) } else { 0.0 };
    let ct = if crop[1].is_finite() { crop[1].clamp(0.0, 0.99) } else { 0.0 };
    let cr = if crop[2].is_finite() { crop[2].clamp(0.0, 0.99) } else { 0.0 };
    let cb = if crop[3].is_finite() { crop[3].clamp(0.0, 0.99) } else { 0.0 };
    let u1 = (1.0 - cr).max(cl + 1e-4).min(1.0);
    let u0 = cl.min(u1);
    let v1 = (1.0 - cb).max(ct + 1e-4).min(1.0);
    let v0 = ct.min(v1);
    [u0 as f32, v0 as f32, u1 as f32, v1 as f32]
}

fn ooxml_crop_to_uv(crop: [i32; 4]) -> [f32; 4] {
    let mut l = crop[0].clamp(0, 99_000);
    let mut t = crop[1].clamp(0, 99_000);
    let mut r = crop[2].clamp(0, 99_000);
    let mut b = crop[3].clamp(0, 99_000);
    if l + r > 99_000 {
        r = (99_000 - l).max(0);
    }
    if t + b > 99_000 {
        b = (99_000 - t).max(0);
    }
    if l + r > 99_000 {
        l = 99_000;
        r = 0;
    }
    if t + b > 99_000 {
        t = 99_000;
        b = 0;
    }
    let u0 = (f64::from(l) / 100_000.0).clamp(0.0, 0.99);
    let v0 = (f64::from(t) / 100_000.0).clamp(0.0, 0.99);
    let u1 = (f64::from(100_000 - r) / 100_000.0).clamp(u0, 1.0);
    let v1 = (f64::from(100_000 - b) / 100_000.0).clamp(v0, 1.0);
    [u0 as f32, v0 as f32, u1 as f32, v1 as f32]
}

pub(crate) enum ImageEmitPlan {
    Skip,
    Plain {
        rect: Rect,
        w_screen: f64,
        h_screen: f64,
    },
    TextureXf {
        transform: [f32; 6],
        w: f32,
        h: f32,
        uv_rect: [f32; 4],
        opacity: f32,
        clip: Option<[f32; 4]>,
        bounds_rect: Rect,
        w_screen: f64,
        h_screen: f64,
    },
    FallbackPlain {
        rect: Rect,
        w_screen: f64,
        h_screen: f64,
        opacity: f32,
    },
}

fn validate_texture_xf_at_scale(
    transform: [f32; 6],
    w: f32,
    h: f32,
    uv_rect: [f32; 4],
    opacity: f32,
    clip: Option<[f32; 4]>,
    scale: f32,
) -> bool {
    if !scale.is_finite() || scale <= 0.0 {
        return false;
    }
    TextureXfParams {
        slot_id: 1,
        transform: [
            transform[0],
            transform[1],
            transform[2],
            transform[3],
            transform[4] * scale,
            transform[5] * scale,
        ],
        w: w * scale,
        h: h * scale,
        uv_rect,
        opacity,
        clip: clip.map(|[x0, y0, x1, y1]| [x0 * scale, y0 * scale, x1 * scale, y1 * scale]),
    }
    .validate()
    .is_ok()
}

pub(crate) fn plan_image_emit(
    screen_xf: &Affine2D,
    w_local: f64,
    h_local: f64,
    uv_rect: [f32; 4],
    eff_alpha: f32,
    clip: Option<[f32; 4]>,
    scale: f64,
) -> ImageEmitPlan {
    if !(w_local.is_finite()
        && h_local.is_finite()
        && w_local > 0.0
        && h_local > 0.0
        && screen_xf.iter().all(|v| v.is_finite())
        && uv_rect.iter().all(|v| v.is_finite())
        && eff_alpha.is_finite()
        && clip.is_none_or(|c| c.iter().all(|v| v.is_finite())))
    {
        return ImageEmitPlan::Skip;
    }

    let opacity = eff_alpha.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return ImageEmitPlan::Skip;
    }

    let sx = screen_xf[0].hypot(screen_xf[1]);
    let sy = screen_xf[2].hypot(screen_xf[3]);
    let w_screen = w_local * sx;
    let h_screen = h_local * sy;
    if !(sx.is_finite()
        && sy.is_finite()
        && sx > 1e-9
        && sy > 1e-9
        && w_screen.is_finite()
        && h_screen.is_finite()
        && w_screen > 0.0
        && h_screen > 0.0)
    {
        return ImageEmitPlan::Skip;
    }

    let ux = screen_xf[0] / sx;
    let uy = screen_xf[1] / sx;
    let vx = screen_xf[2] / sy;
    let vy = screen_xf[3] / sy;
    let unit_det = ux * vy - uy * vx;
    if !unit_det.is_finite() || unit_det.abs() < f64::from(TextureXfParams::MIN_DET) {
        return ImageEmitPlan::Skip;
    }

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (lx, ly) in [(0.0, 0.0), (w_local, 0.0), (w_local, h_local), (0.0, h_local)] {
        let (x, y) = apply(screen_xf, lx, ly);
        if !x.is_finite() || !y.is_finite() {
            return ImageEmitPlan::Skip;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }

    if (max_x - min_x) < 0.5 && (max_y - min_y) < 0.5 {
        return ImageEmitPlan::Skip;
    }

    let fully_in_clip = match clip {
        Some([cx0, cy0, cx1, cy1]) => {
            let (vx0, vy0, vx1, vy1) = (f64::from(cx0), f64::from(cy0), f64::from(cx1), f64::from(cy1));
            if max_x <= vx0 || min_x >= vx1 || max_y <= vy0 || min_y >= vy1 {
                return ImageEmitPlan::Skip;
            }
            min_x >= vx0 && min_y >= vy0 && max_x <= vx1 && max_y <= vy1
        }
        None => true,
    };

    let bounds_rect = Rect::new(
        min_x as f32,
        min_y as f32,
        (max_x - min_x) as f32,
        (max_y - min_y) as f32,
    );
    if !(bounds_rect.x().is_finite()
        && bounds_rect.y().is_finite()
        && bounds_rect.w().is_finite()
        && bounds_rect.h().is_finite()
        && bounds_rect.w() > 0.0
        && bounds_rect.h() > 0.0)
    {
        return ImageEmitPlan::Skip;
    }

    let u0 = uv_rect[0].clamp(0.0, 1.0);
    let v0 = uv_rect[1].clamp(0.0, 1.0);
    let u1 = uv_rect[2].clamp(u0, 1.0);
    let v1 = uv_rect[3].clamp(v0, 1.0);
    let uv = [u0, v0, u1, v1];

    let has_crop =
        uv[0] > 1e-5 || uv[1] > 1e-5 || uv[2] < 1.0 - 1e-5 || uv[3] < 1.0 - 1e-5;
    let is_axis_aligned_unflipped =
        uy.abs() <= 1e-6 && vx.abs() <= 1e-6 && ux > 0.0 && vy > 0.0;
    let is_opaque = opacity >= 1.0 - 1e-6;

    if is_axis_aligned_unflipped && !has_crop && is_opaque && fully_in_clip {
        return ImageEmitPlan::Plain {
            rect: bounds_rect,
            w_screen,
            h_screen,
        };
    }

    // Factor out excess scale if local quad exceeds 8,192 logical px so 1× and
    // 2× HiDPI wire coordinates stay well within `TextureXfParams::MAX_COORD` (32,768).
    let q = (w_screen.max(h_screen) / 8_192.0).max(1.0);
    let transform = [
        (ux * q) as f32,
        (uy * q) as f32,
        (vx * q) as f32,
        (vy * q) as f32,
        screen_xf[4] as f32,
        screen_xf[5] as f32,
    ];
    let w_out = (w_screen / q) as f32;
    let h_out = (h_screen / q) as f32;

    let eff_scale = if scale.is_finite() && scale > 0.0 {
        scale as f32
    } else {
        1.0
    };
    let valid_wire = validate_texture_xf_at_scale(transform, w_out, h_out, uv, opacity, clip, 1.0)
        && validate_texture_xf_at_scale(transform, w_out, h_out, uv, opacity, clip, 2.0)
        && validate_texture_xf_at_scale(transform, w_out, h_out, uv, opacity, clip, eff_scale);

    if valid_wire {
        ImageEmitPlan::TextureXf {
            transform,
            w: w_out,
            h: h_out,
            uv_rect: uv,
            opacity,
            clip,
            bounds_rect,
            w_screen,
            h_screen,
        }
    } else {
        ImageEmitPlan::FallbackPlain {
            rect: bounds_rect,
            w_screen,
            h_screen,
            opacity,
        }
    }
}

/// Lowers an anchored sheet [`officina_grid::charts::Picture`] into Pergola
/// nodes (`Node::Image` for plain uncropped unrotated pictures, native
/// `Node::ImageXf` for cropped or rotated pictures, or a placeholder box when
/// the image cannot be decoded).
pub fn picture_nodes(
    bytes: &[u8],
    crop: [i32; 4],
    rotation: i32,
    w: f32,
    h: f32,
    eff_scale: f64,
) -> Vec<Node> {
    picture_nodes_with_decoder(
        bytes,
        crop,
        rotation,
        w,
        h,
        eff_scale,
        officina_text::picture::decoder(),
    )
}

/// Same as [`picture_nodes`], with an explicit picture decoder for headless tests.
pub fn picture_nodes_with_decoder(
    bytes: &[u8],
    crop: [i32; 4],
    rotation: i32,
    w: f32,
    h: f32,
    eff_scale: f64,
    decoder: Option<&dyn PictureDecoder>,
) -> Vec<Node> {
    let mut out = Vec::new();
    if !w.is_finite() || !h.is_finite() || w < 1.0 || h < 1.0 {
        return out;
    }

    let angle = rotation.rem_euclid(360 * 60_000);
    let (sin, cos) = match angle {
        0 => (0.0, 1.0),
        5_400_000 => (1.0, 0.0),
        10_800_000 => (0.0, -1.0),
        16_200_000 => (-1.0, 0.0),
        _ => (f64::from(angle) / 60_000.0).to_radians().sin_cos(),
    };
    let (cx, cy) = (f64::from(w) * 0.5, f64::from(h) * 0.5);
    let m: Affine2D = [
        cos,
        sin,
        -sin,
        cos,
        cx - cos * cx + sin * cy,
        cy - sin * cx - cos * cy,
    ];
    let uv_rect = ooxml_crop_to_uv(crop);

    match plan_image_emit(&m, f64::from(w), f64::from(h), uv_rect, 1.0, None, eff_scale) {
        ImageEmitPlan::Skip => {}
        ImageEmitPlan::Plain { rect, w_screen, h_screen } => {
            let (rw, rh) = req_decode_dims(w_screen, h_screen, TextureXfParams::FULL_UV, eff_scale);
            match decode_cached_image(bytes, 0, 0, rw, rh, decoder) {
                Some(image) => out.push(Node::Image { rect, image }),
                None => out.push(Node::Rect {
                    rect,
                    fill: Color::rgba(0.85, 0.86, 0.88, 1.0),
                    radius: 0.0,
                }),
            }
        }
        ImageEmitPlan::TextureXf {
            transform,
            w: w_out,
            h: h_out,
            uv_rect: uv,
            opacity: op,
            clip,
            bounds_rect,
            w_screen,
            h_screen,
        } => {
            let (rw, rh) = req_decode_dims(w_screen, h_screen, uv, eff_scale);
            match decode_cached_image(bytes, 0, 0, rw, rh, decoder) {
                Some(image) => out.push(Node::ImageXf {
                    image,
                    transform,
                    w: w_out,
                    h: h_out,
                    uv_rect: uv,
                    opacity: op,
                    clip,
                }),
                None => out.push(Node::Rect {
                    rect: bounds_rect,
                    fill: Color::rgba(0.85, 0.86, 0.88, op),
                    radius: 0.0,
                }),
            }
        }
        ImageEmitPlan::FallbackPlain { rect, w_screen, h_screen, opacity: op } => {
            let (rw, rh) = req_decode_dims(w_screen, h_screen, uv_rect, eff_scale);
            match decode_cached_image(bytes, 0, 0, rw, rh, decoder) {
                Some(image) => out.push(Node::Image { rect, image }),
                None => out.push(Node::Rect {
                    rect,
                    fill: Color::rgba(0.85, 0.86, 0.88, op),
                    radius: 0.0,
                }),
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_diagram::model::{Fill, MediaItem, Shape, ShapeStyle, Stroke};
    use officina_diagram::native::write_diagram;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockDecoder {
        w: u32,
        h: u32,
        calls: AtomicUsize,
    }

    impl MockDecoder {
        fn new(w: u32, h: u32) -> Self {
            Self { w, h, calls: AtomicUsize::new(0) }
        }
    }

    impl PictureDecoder for MockDecoder {
        fn decode(&self, bytes: &[u8], _target: Option<(u32, u32)>) -> Option<officina_text::picture::Pixels> {
            if bytes.is_empty() {
                return None;
            }
            self.calls.fetch_add(1, Ordering::Relaxed);
            let rgba = vec![200u8; (self.w * self.h * 4) as usize];
            Some(officina_text::picture::Pixels { width: self.w, height: self.h, rgba })
        }

        fn size(&self, bytes: &[u8]) -> Option<(u32, u32)> {
            (!bytes.is_empty()).then_some((self.w, self.h))
        }
    }

    #[test]
    fn embedded_diagram_images_emit_native_image_xf_and_skip_singular() {
        let mut diag = Diagram::new();
        diag.pages[0].width_in = 6.0;
        diag.pages[0].height_in = 4.0;
        let media_id = 42u32;
        let payload = b"mock-sheet-diagram-image-v1".to_vec();
        diag.media.push(MediaItem {
            id: media_id,
            mime: "image/png".into(),
            bytes: payload,
            natural_w: 32,
            natural_h: 24,
        });

        // 1. Rotated (30 deg) + UV-cropped + translucent (0.6) -> Node::ImageXf.
        let mut s_xf1 = Shape::new_rect(10, 1.5, 2.0, 1.5, 1.0);
        s_xf1.xform.angle = 30.0_f64.to_radians();
        s_xf1.style = ShapeStyle {
            fill: Some(Fill::Picture { media: media_id, crop: [0.1, 0.2, 0.15, 0.05] }),
            stroke: Some(Stroke::none()),
            opacity: Some(0.6),
            ..Default::default()
        };
        diag.pages[0].add_shape(s_xf1);

        // 2. Flipped + rotated (-15 deg) + translucent (0.5) -> Node::ImageXf sharing cached ImageId.
        let mut s_xf2 = Shape::new_rect(11, 3.5, 2.0, 1.5, 1.0);
        s_xf2.xform.angle = (-15.0_f64).to_radians();
        s_xf2.xform.flip_x = true;
        s_xf2.style = ShapeStyle {
            fill: Some(Fill::Picture { media: media_id, crop: [0.1, 0.2, 0.15, 0.05] }),
            stroke: Some(Stroke::none()),
            opacity: Some(0.5),
            ..Default::default()
        };
        diag.pages[0].add_shape(s_xf2);

        // 3. Plain axis-aligned opaque uncropped -> Node::Image.
        let mut s_plain = Shape::new_rect(12, 5.0, 2.0, 1.0, 1.0);
        s_plain.style = ShapeStyle {
            fill: Some(Fill::Picture { media: media_id, crop: [0.0; 4] }),
            stroke: Some(Stroke::none()),
            opacity: Some(1.0),
            ..Default::default()
        };
        diag.pages[0].add_shape(s_plain);

        // 4. Degenerate zero-width shape (singular) -> skipped cleanly.
        let mut s_singular = Shape::new_rect(13, 2.0, 1.0, 0.0, 1.0);
        s_singular.style = ShapeStyle {
            fill: Some(Fill::Picture { media: media_id, crop: [0.0; 4] }),
            stroke: Some(Stroke::none()),
            opacity: Some(0.8),
            ..Default::default()
        };
        diag.pages[0].add_shape(s_singular);

        let bytes = write_diagram(&diag, None).unwrap();
        let dec = MockDecoder::new(32, 24);
        let theme = pergola::theme::Semantic::LIGHT;
        let nodes = diagram_nodes_with_decoder(&bytes, 0, 600.0, 400.0, &theme, 1.0, Some(&dec));

        let xfs: Vec<_> = nodes
            .iter()
            .filter_map(|n| match n {
                Node::ImageXf { image, transform, w, h, uv_rect, opacity, clip } => {
                    Some((image.data().id, *transform, *w, *h, *uv_rect, *opacity, *clip))
                }
                _ => None,
            })
            .collect();
        let plains: Vec<_> = nodes
            .iter()
            .filter_map(|n| match n {
                Node::Image { image, rect } => Some((image.data().id, *rect)),
                _ => None,
            })
            .collect();

        assert_eq!(xfs.len(), 2, "expected 2 Node::ImageXf nodes, got {xfs:?}");
        assert_eq!(plains.len(), 1, "expected 1 plain Node::Image node");
        assert_eq!(xfs[0].0, xfs[1].0, "transformed placements must share cached ImageId");
        assert_eq!(xfs[0].0, plains[0].0, "plain and transformed placements must share cached ImageId");
        assert_eq!(dec.calls.load(Ordering::Relaxed), 1, "media decoded once and cached");

        for &(_, xf, w, h, uv, op, clip) in &xfs {
            assert!(validate_texture_xf_at_scale(xf, w, h, uv, op, clip, 1.0));
            assert!(validate_texture_xf_at_scale(xf, w, h, uv, op, clip, 2.0));
            assert!((uv[0] - 0.1).abs() < 1e-4 && (uv[1] - 0.2).abs() < 1e-4);
            assert!((uv[2] - 0.85).abs() < 1e-4 && (uv[3] - 0.95).abs() < 1e-4);
            assert!((op - 0.6).abs() < 1e-3 || (op - 0.5).abs() < 1e-3);
            assert_eq!(clip, Some([0.0, 0.0, 600.0, 400.0]));
        }

        // Without a decoder, falls back to placeholder rects (no panics, no ImageXf).
        let no_dec_nodes = diagram_nodes_with_decoder(&bytes, 0, 600.0, 400.0, &theme, 1.0, None);
        assert!(!no_dec_nodes.iter().any(|n| matches!(n, Node::Image { .. } | Node::ImageXf { .. })));
    }

    #[test]
    fn sheet_picture_nodes_emit_image_xf_for_crop_and_rotation_and_plain_otherwise() {
        let dec = MockDecoder::new(64, 48);
        let raw = b"mock-sheet-floating-picture-v1";

        // 1. Uncropped, unrotated -> plain Node::Image.
        let plain = picture_nodes_with_decoder(raw, [0; 4], 0, 200.0, 120.0, 1.0, Some(&dec));
        let Node::Image { rect, image: img_plain } = &plain[0] else {
            panic!("expected plain Node::Image for uncropped unrotated sheet picture");
        };
        assert_eq!((rect.x(), rect.y(), rect.w(), rect.h()), (0.0, 0.0, 200.0, 120.0));

        // 2. Cropped -> native Node::ImageXf with UV sub-rect.
        let cropped = picture_nodes_with_decoder(raw, [10_000, 20_000, 15_000, 5_000], 0, 200.0, 120.0, 1.0, Some(&dec));
        let Node::ImageXf { image: img_crop, transform, w, h, uv_rect, opacity, clip } = &cropped[0] else {
            panic!("expected Node::ImageXf for cropped sheet picture");
        };
        assert!((uv_rect[0] - 0.1).abs() < 1e-5 && (uv_rect[1] - 0.2).abs() < 1e-5);
        assert!((uv_rect[2] - 0.85).abs() < 1e-5 && (uv_rect[3] - 0.95).abs() < 1e-5);
        assert_eq!(*opacity, 1.0);
        assert!(clip.is_none());
        assert!(validate_texture_xf_at_scale(*transform, *w, *h, *uv_rect, *opacity, *clip, 1.0));
        assert!(validate_texture_xf_at_scale(*transform, *w, *h, *uv_rect, *opacity, *clip, 2.0));

        // 3. 90-degree clockwise rotation (5_400_000) -> native Node::ImageXf preserving center (100, 60).
        let rot90 = picture_nodes_with_decoder(raw, [0; 4], 5_400_000, 200.0, 120.0, 1.0, Some(&dec));
        let Node::ImageXf { image: img_rot, transform: t90, w: w90, h: h90, uv_rect: uv90, opacity: op90, clip: c90 } = &rot90[0] else {
            panic!("expected Node::ImageXf for 90-deg rotated sheet picture");
        };
        assert_eq!(img_rot.data().id, img_plain.data().id, "rotated picture reuses cached raw ImageId");
        let _ = img_crop;
        // Center (w/2, h/2) maps to (100, 60).
        let cx = t90[0] * (*w90 * 0.5) + t90[2] * (*h90 * 0.5) + t90[4];
        let cy = t90[1] * (*w90 * 0.5) + t90[3] * (*h90 * 0.5) + t90[5];
        assert!((cx - 100.0).abs() < 1e-3 && (cy - 60.0).abs() < 1e-3, "center drifted: ({cx}, {cy})");
        assert!(validate_texture_xf_at_scale(*t90, *w90, *h90, *uv90, *op90, *c90, 1.0));
        assert!(validate_texture_xf_at_scale(*t90, *w90, *h90, *uv90, *op90, *c90, 2.0));
    }

    #[test]
    fn plan_image_emit_guards_singular_large_quad_and_2x_hidpi_fallback() {
        let full = TextureXfParams::FULL_UV;

        // Singular / non-finite / zero-opacity -> Skip.
        for (xf, w, h, op) in [
            ([0.0, 0.0, 0.0, 0.0, 10.0, 10.0], 100.0, 80.0, 1.0),
            ([1.0, 2.0, 2.0, 4.0, 10.0, 10.0], 100.0, 80.0, 1.0),
            ([1.0, 0.0, 1.0, 1e-5, 10.0, 10.0], 100.0, 80.0, 1.0),
            ([f64::NAN, 0.0, 0.0, 1.0, 10.0, 10.0], 100.0, 80.0, 1.0),
            ([1.0, 0.0, 0.0, 1.0, 10.0, 10.0], 100.0, 80.0, 0.0),
        ] {
            assert!(matches!(plan_image_emit(&xf, w, h, full, op, None, 1.0), ImageEmitPlan::Skip));
        }

        // Large 12,000 × 9,000 quad factors scale into transform so 1× & 2× both validate.
        match plan_image_emit(&[1.0, 0.0, 0.0, 1.0, 10.0, 10.0], 12_000.0, 9_000.0, [0.1, 0.1, 0.9, 0.9], 0.8, None, 1.0) {
            ImageEmitPlan::TextureXf { transform, w, h, uv_rect, opacity, clip, .. } => {
                assert!(w <= 8_192.5 && h <= 8_192.5);
                assert!(validate_texture_xf_at_scale(transform, w, h, uv_rect, opacity, clip, 1.0));
                assert!(validate_texture_xf_at_scale(transform, w, h, uv_rect, opacity, clip, 2.0));
            }
            _ => panic!("expected factored TextureXf for 12,000px quad"),
        }

        // Out-of-2×-HiDPI translation (20,000 -> 40,000 > 32,768) -> FallbackPlain.
        assert!(matches!(
            plan_image_emit(&[1.0, 0.0, 0.0, 1.0, 20_000.0, 10.0], 100.0, 80.0, [0.1, 0.1, 0.9, 0.9], 0.8, None, 1.0),
            ImageEmitPlan::FallbackPlain { .. }
        ));
    }
}
