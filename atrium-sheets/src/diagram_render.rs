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

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use fresco_protocol::{FillPaint, FillParams, FILL_MAX_COORD};
use officina_diagram::draw::{dash_lengths_pt, draw_page, DrawItem, DrawOptions, DrawPaint};
use officina_diagram::geom::{apply, mul, Affine2D, FillRule, PathStep};
use officina_diagram::model::{
    Diagram, LineCap, LineJoin, Page, PageId, Rgba, ShapeId, ShapeKind, MAX_GROUP_DEPTH,
    MAX_INHERIT_DEPTH, MAX_SHAPES_PER_PAGE,
};
use officina_diagram::units::PT_PER_IN;
use officina_text::layout::PinnedFonts;
use officina_text::paint::Item as TextPaintItem;
use pergola::geom::{Point, Rect};
use pergola::glyphs::Glyph as PGlyph;
use pergola::node::Node;
use pergola::shape::{Cap, Join, Paint, PathData, Shape as PShape, Stroke as PStroke};
use pergola::Color;
use pergola_document::Faces;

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
/// nodes (`Node::Fill`, `Node::Glyphs`, `Node::Rect`) inside `(0..w, 0..h)` px.
pub fn diagram_nodes(
    bytes: &[u8],
    page_index: u32,
    w: f32,
    h: f32,
    theme: &pergola::theme::Semantic,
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
            DrawItem::Image { xf, w_pt, h_pt, .. } => {
                // `atrium-sheets` deliberately links zero in-process image decoders;
                // emit a crisp subtle placeholder box for any nested raster media.
                if eff_alpha <= 0.0
                    || !xf.iter().all(|v| v.is_finite())
                    || !w_pt.is_finite()
                    || !h_pt.is_finite()
                    || *w_pt <= 0.0
                    || *h_pt <= 0.0
                {
                    continue;
                }
                let m = mul(&base_xf, xf);
                let (x0, y0) = apply(&m, 0.0, 0.0);
                let (x1, y1) = apply(&m, *w_pt, *h_pt);
                if [x0, y0, x1, y1].into_iter().all(f64::is_finite) {
                    let rx = x0.min(x1) as f32;
                    let ry = y0.min(y1) as f32;
                    let rw = (x1 - x0).abs() as f32;
                    let rh = (y1 - y0).abs() as f32;
                    if rw >= 1.0 && rh >= 1.0 {
                        out.push(Node::Rect {
                            rect: Rect::new(rx, ry, rw, rh),
                            fill: Color::rgba(0.85, 0.86, 0.88, eff_alpha),
                            radius: 0.0,
                        });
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
