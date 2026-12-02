use super::{Drawing, DrawingContent, FontFiles, Fonts, Page, Pdf, Shaper, LU};
use folium_content::ops::Op;
use folium_content::{Cap, Join};
use officina_diagram::draw::{dash_lengths_pt, draw_page, DrawItem, DrawOptions, DrawPaint, DrawStroke};
use officina_diagram::geom::{mul, Affine2D, FillRule, PathStep};
use officina_diagram::model::{
    Diagram, LineCap, LineJoin, MediaId, Page as DiagPage, PageId, Rgba, ShapeId, ShapeKind,
    MAX_GROUP_DEPTH, MAX_INHERIT_DEPTH, MAX_SHAPES_PER_PAGE,
};
use officina_diagram::units::PT_PER_IN;
use officina_draw::chart::{Align, Prim};
use std::collections::HashSet;
use std::io::{self, Write};

/// Maximum nested `PushGroup` stack depth tracked during embedded diagram PDF emission.
const MAX_DIAGRAM_GROUP_STACK: usize = 64;
/// Cache key namespace for embedded diagram media XObjects on a sheet
/// (disjoint from Write `0..2^32`, Slides `1 << 32`, and Diagram `1 << 33`;
/// bits `32..47` carry `drawing_id & 0xFFFF`, bits `0..31` carry full `MediaId`).
const SHEET_DIAGRAM_MEDIA_KEY: u64 = 1 << 48;

pub(super) struct Tile {
    pub origin: [f64; 2],
    pub clip: [f64; 4],
    pub scale: f64,
    pub height: f64,
}

pub(super) fn paint<W: Write>(
    pdf: &mut Pdf<W>, page: &mut Page, drawings: &[Drawing], tile: Tile,
    fonts: &dyn Fonts, files: &dyn FontFiles,
) -> io::Result<()> {
    let [left, top, width, height] = tile.clip;
    let k = tile.scale;
    let ph = tile.height;
    for (id, drawing) in drawings.iter().enumerate() {
        let [x, y, w, h] = drawing.bounds;
        let (x, y, w, h) = (tile.origin[0] + x * k, tile.origin[1] + y * k, w * k, h * k);
        let [bx, by, bw, bh] = drawing.paint_bounds();
        let (bx, by) = (tile.origin[0] + bx * k, tile.origin[1] + by * k);
        let (x0, y0) = (bx.max(left), by.max(top));
        let (x1, y1) = ((bx + bw * k).min(left + width), (by + bh * k).min(top + height));
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        page.c.extend([Op::Save, Op::Rect(x0, ph - y1, x1 - x0, y1 - y0), Op::Clip, Op::EndPath]);
        match &drawing.content {
            DrawingContent::Picture { bytes, crop, .. } => {
                let [l, t, r, b] = crop.map(i64::from);
                let (visible_w, visible_h) = (100_000 - l - r, 100_000 - t - b);
                if visible_w > 0 && visible_h > 0 && [l, t, r, b].into_iter().all(|side| side < 100_000) {
                    // Crop embedded pixels before rotating. A PDF clip alone
                    // can admit an adjacent source pixel at a rasterized edge.
                    let (name, source) = if crop.iter().any(|&side| side > 0) {
                        let Some(picture) = pdf.cropped_picture(page, id as u64, bytes, *crop)? else {
                            return Err(io::Error::new(io::ErrorKind::InvalidData, "Could not decode a picture crop in the print area"));
                        };
                        picture
                    } else {
                        let name = pdf.picture(page, id as u64, || Some(bytes.to_vec()))?
                            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Could not decode a picture in the print area"))?;
                        (name, [0.0, 0.0, 1.0, 1.0])
                    };
                    let [source_x, source_y, source_w, source_h] = source.map(|v| v * 100_000.0);
                    let (sin, cos) = drawing.rotation();
                    let (sx, sy) = (w / visible_w as f64, h / visible_h as f64);
                    // Local picture coordinates point down. Rotate about the center
                    // while mapping to the PDF coordinate system, which points up.
                    let (cx, cy) = (x + w / 2.0, ph - y - h / 2.0);
                    page.c.extend([
                        Op::Transform([cos, -sin, -sin, -cos,
                            cx - cos * w / 2.0 + sin * h / 2.0,
                            cy + sin * w / 2.0 + cos * h / 2.0]),
                        Op::Rect(0.0, 0.0, w, h), Op::Clip, Op::EndPath,
                        Op::Transform([source_w * sx, 0.0, 0.0, -source_h * sy,
                            (source_x - l as f64) * sx, (source_y + source_h - t as f64) * sy]),
                        Op::XObject(name),
                    ]);
                }
            }
            DrawingContent::Chart(prims) => {
                let point = |a: f32, b: f32| (x + f64::from(a) * k, ph - y - f64::from(b) * k);
                let rgb = |color: [f32; 4]| [color[0] as f64, color[1] as f64, color[2] as f64];
                let lu = |v: f64| (v * LU as f64).round() as i64;
                for prim in prims {
                    match prim {
                        Prim::Rect { x, y, w, h, color } => {
                            let (a, b) = point(*x, *y + *h);
                            page.c.extend([Op::FillRgb(rgb(*color)), Op::Rect(a, b, f64::from(*w) * k, f64::from(*h) * k), Op::Fill]);
                        }
                        Prim::Line { pts, width, color } => {
                            page.c.extend([Op::StrokeRgb(rgb(*color)), Op::LineWidth(f64::from(*width) * k)]);
                            path(&mut page.c, pts.iter().map(|&(a, b)| point(a, b)), false);
                        }
                        Prim::Area { pts, color } => {
                            page.c.push(Op::FillRgb(rgb(*color)));
                            path(&mut page.c, pts.iter().map(|&(a, b)| point(a, b)), true);
                        }
                        Prim::Dot { x, y, r, color } => {
                            page.c.push(Op::FillRgb(rgb(*color)));
                            path(&mut page.c, arc(*x, *y, *r, 0.0, std::f32::consts::TAU).map(|(a, b)| point(a, b)), true);
                        }
                        Prim::Wedge { cx, cy, r_in, r_out, a0, a1, color } => {
                            let outer = arc(*cx, *cy, *r_out, *a0, *a1);
                            let inner = arc(*cx, *cy, *r_in, *a1, *a0);
                            page.c.push(Op::FillRgb(rgb(*color)));
                            path(&mut page.c, outer.chain(inner).map(|(a, b)| point(a, b)), true);
                        }
                        Prim::Text { x, y, text, size, color, align, bold } => {
                            let (a, b) = point(*x, *y);
                            let color = color[..3].iter().fold(0, |rgb, c| (rgb << 8) | (c * 255.0).round() as u32);
                            let shaper = Shaper::new(fonts, f64::from(*size) * k);
                            let (para, layout, width) = shaper.lay(text, *bold, Some(color));
                            let left = lu(a) - match align {
                                Align::Start => 0,
                                Align::Middle => width / 2,
                                Align::End => width,
                            };
                            let mut items = Vec::new();
                            shaper.paint(&mut items, &para, &layout, left, |_| lu(ph - b));
                            pdf.items(page, items, ph, files, &|_| None)?;
                        }
                    }
                }
            }
            DrawingContent::Diagram { bytes, page_index } => {
                paint_diagram(pdf, page, id, bytes, *page_index, [x, ph - y - h, w, h], fonts, files)?;
            }
        }
        page.c.push(Op::Restore);
    }
    Ok(())
}

/// Emits an embedded `.odiagram` page as native PDF vector paths, banded
/// gradients, subsetted glyphs, and deduplicated images inside `frame_pdf`
/// (`[x, y_bottom, w, h]` in PDF points, bottom-left Y-up).
#[allow(clippy::too_many_arguments)]
fn paint_diagram<W: Write>(
    pdf: &mut Pdf<W>,
    page: &mut Page,
    drawing_id: usize,
    bytes: &[u8],
    page_index: u32,
    frame_pdf: [f64; 4],
    fonts: &dyn Fonts,
    files: &dyn FontFiles,
) -> io::Result<()> {
    let [fx, fy_bottom, fw, fh] = frame_pdf;
    if !fx.is_finite() || !fy_bottom.is_finite() || !fw.is_finite() || !fh.is_finite() || fw <= 0.0 || fh <= 0.0 {
        return Ok(());
    }
    let Ok(doc) = officina_diagram::native::read_diagram(bytes) else {
        emit_diagram_placeholder(&mut page.c, fx, fy_bottom, fw, fh);
        return Ok(());
    };
    let idx = page_index as usize;
    let Some(dpage) = doc.pages.get(idx) else {
        emit_diagram_placeholder(&mut page.c, fx, fy_bottom, fw, fh);
        return Ok(());
    };
    if !diagram_page_chain_within_budget(&doc, idx) {
        emit_diagram_placeholder(&mut page.c, fx, fy_bottom, fw, fh);
        return Ok(());
    }
    let dw = if dpage.width_in.is_finite() && dpage.width_in > 0.0 {
        (dpage.width_in * PT_PER_IN).clamp(1.0, 1_000_000.0)
    } else {
        11.0 * PT_PER_IN
    };
    let dh = if dpage.height_in.is_finite() && dpage.height_in > 0.0 {
        (dpage.height_in * PT_PER_IN).clamp(1.0, 1_000_000.0)
    } else {
        8.5 * PT_PER_IN
    };
    let scale = (fw / dw).min(fh / dh);
    if !scale.is_finite() || scale <= 0.0 {
        return Ok(());
    }
    let scaled_w = dw * scale;
    let scaled_h = dh * scale;
    let ox = fx + (fw - scaled_w) * 0.5;
    let oy_top = fy_bottom + (fh - scaled_h) * 0.5 + scaled_h;
    // Map diagram page points (top-left Y-down) into PDF points (bottom-left Y-up).
    let base: Affine2D = [scale, 0.0, 0.0, -scale, ox, oy_top];

    let opts = DrawOptions {
        for_print: true,
        include_background: true,
        page_fill: None,
    };
    let items = draw_page(&doc, idx, fonts, &opts);

    page.c.extend([
        Op::Save,
        Op::Rect(fx, fy_bottom, fw, fh),
        Op::Clip,
        Op::EndPath,
        Op::Transform(base),
    ]);

    let mut opacity_stack: Vec<f64> = Vec::with_capacity(8);
    opacity_stack.push(1.0);
    let no_doc_img = |_: u32| None;

    for it in &items {
        let cur_opacity = *opacity_stack.last().unwrap_or(&1.0);
        match it {
            DrawItem::PushGroup { opacity, .. } => {
                let op = if opacity.is_finite() { f64::from(*opacity).clamp(0.0, 1.0) } else { 1.0 };
                if opacity_stack.len() < MAX_DIAGRAM_GROUP_STACK {
                    opacity_stack.push((cur_opacity * op).clamp(0.0, 1.0));
                }
            }
            DrawItem::PopGroup => {
                if opacity_stack.len() > 1 {
                    opacity_stack.pop();
                }
            }
            DrawItem::Path { steps, fill_rule, fill, stroke, .. } => {
                if cur_opacity <= 0.0 || steps.is_empty() {
                    continue;
                }
                let Some(aabb) = diagram_steps_aabb(steps) else {
                    continue;
                };
                let mut geo = Vec::with_capacity(steps.len());
                diagram_steps_to_ops(steps, &mut geo);
                if geo.is_empty() {
                    continue;
                }
                if let Some(paint) = fill {
                    emit_diagram_fill(page, &geo, *fill_rule, paint, aabb, cur_opacity);
                }
                if let Some(st) = stroke {
                    emit_diagram_stroke(page, &geo, st, scale, cur_opacity);
                }
            }
            DrawItem::Image { media, xf, w_pt, h_pt, crop, .. } => {
                if cur_opacity <= 0.0
                    || !xf.iter().all(|v| v.is_finite())
                    || !w_pt.is_finite()
                    || !h_pt.is_finite()
                    || *w_pt <= 0.0
                    || *h_pt <= 0.0
                {
                    continue;
                }
                emit_diagram_image(pdf, page, &doc, drawing_id, *media, xf, *w_pt, *h_pt, *crop, cur_opacity)?;
            }
            DrawItem::Text { xf, items: text_items, .. } => {
                if cur_opacity <= 0.0 || text_items.is_empty() || !xf.iter().all(|v| v.is_finite()) {
                    continue;
                }
                let eff_alpha = scale_alpha(255, cur_opacity);
                if eff_alpha == 0 {
                    continue;
                }
                let lu = LU as f64;
                let m = mul(xf, &[lu, 0.0, 0.0, -lu, 0.0, 0.0]);
                if !m.iter().all(|v| v.is_finite()) {
                    continue;
                }
                page.c.push(Op::Save);
                push_diagram_alpha(page, eff_alpha, eff_alpha);
                page.c.push(Op::Transform(m));
                pdf.items(page, text_items.iter().cloned(), 0.0, files, &no_doc_img)?;
                page.c.push(Op::Restore);
            }
        }
    }

    page.c.push(Op::Restore);
    Ok(())
}

/// Verifies that walking `page_idx` and its cycle-guarded `back_page` chain
/// stays strictly within `MAX_SHAPES_PER_PAGE` total visits (rejecting
/// exponential `2^k` group-DAG bombs before `draw_page` runs).
fn diagram_page_chain_within_budget(doc: &Diagram, page_idx: usize) -> bool {
    fn walk(page: &DiagPage, sid: ShapeId, depth: usize, remaining: &mut usize) -> bool {
        if depth > MAX_GROUP_DEPTH {
            return true;
        }
        if *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        let Some(shape) = page.shape(sid) else { return true };
        if shape.kind == ShapeKind::Group {
            for &cid in &shape.children {
                if !walk(page, cid, depth + 1, remaining) {
                    return false;
                }
            }
        }
        true
    }
    fn walk_page(page: &DiagPage, remaining: &mut usize) -> bool {
        page.top_level.iter().all(|&sid| walk(page, sid, 0, remaining))
    }

    let Some(first) = doc.pages.get(page_idx) else {
        return false;
    };
    let mut remaining = MAX_SHAPES_PER_PAGE;
    let mut seen: HashSet<PageId> = HashSet::new();
    seen.insert(first.id);
    if !walk_page(first, &mut remaining) {
        return false;
    }
    let mut next_back = first.back_page;
    for _ in 0..MAX_INHERIT_DEPTH {
        let Some(bp_id) = next_back else { break };
        if !seen.insert(bp_id) {
            break;
        }
        let Some(bp) = doc.page(bp_id) else { break };
        if !walk_page(bp, &mut remaining) {
            return false;
        }
        next_back = bp.back_page;
    }
    true
}

fn emit_diagram_placeholder(ops: &mut Vec<Op>, x: f64, y: f64, w: f64, h: f64) {
    ops.extend([
        Op::Save,
        Op::FillRgb([0.96, 0.97, 0.98]),
        Op::StrokeRgb([0.60, 0.65, 0.69]),
        Op::LineWidth(0.75),
        Op::Dash(vec![4.0, 3.0], 0.0),
        Op::Rect(x, y, w, h),
        Op::Fill,
        Op::Rect(x, y, w, h),
        Op::Stroke,
        Op::Restore,
    ]);
}

fn rgba_rgb(c: Rgba) -> [f64; 3] {
    [
        f64::from((c >> 24) & 0xFF) / 255.0,
        f64::from((c >> 16) & 0xFF) / 255.0,
        f64::from((c >> 8) & 0xFF) / 255.0,
    ]
}

fn rgba_alpha(c: Rgba) -> u8 {
    (c & 0xFF) as u8
}

fn scale_alpha(alpha: u8, opacity: f64) -> u8 {
    (f64::from(alpha) * opacity.clamp(0.0, 1.0)).round().clamp(0.0, 255.0) as u8
}

fn push_diagram_alpha(page: &mut Page, fill_a: u8, stroke_a: u8) {
    if let Some(op) = page.alpha(fill_a, stroke_a) {
        page.c.push(op);
    }
}

fn diagram_steps_aabb(steps: &[PathStep]) -> Option<[f64; 4]> {
    let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    let mut push = |x: f64, y: f64| {
        if x.is_finite() && y.is_finite() {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    };
    for s in steps {
        match *s {
            PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) => push(x, y),
            PathStep::CubicTo(a, b, c, d, x, y) => {
                push(a, b);
                push(c, d);
                push(x, y);
            }
            PathStep::Close => {}
        }
    }
    (x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()).then_some([x0, y0, x1, y1])
}

fn diagram_steps_to_ops(steps: &[PathStep], out: &mut Vec<Op>) {
    for s in steps {
        match *s {
            PathStep::MoveTo(x, y) if x.is_finite() && y.is_finite() => out.push(Op::MoveTo(x, y)),
            PathStep::LineTo(x, y) if x.is_finite() && y.is_finite() => out.push(Op::LineTo(x, y)),
            PathStep::CubicTo(a, b, c, d, x, y)
                if [a, b, c, d, x, y].into_iter().all(f64::is_finite) =>
            {
                out.push(Op::CurveTo([a, b, c, d, x, y]));
            }
            PathStep::Close => out.push(Op::ClosePath),
            _ => {}
        }
    }
}

fn emit_diagram_fill(
    page: &mut Page,
    geo: &[Op],
    fill_rule: FillRule,
    paint: &DrawPaint,
    aabb: [f64; 4],
    group_opacity: f64,
) {
    match paint {
        DrawPaint::Solid(c) => {
            let eff_a = scale_alpha(rgba_alpha(*c), group_opacity);
            if eff_a == 0 {
                return;
            }
            page.c.push(Op::Save);
            page.c.push(Op::FillRgb(rgba_rgb(*c)));
            push_diagram_alpha(page, eff_a, 255);
            page.c.extend(geo.iter().cloned());
            page.c.push(match fill_rule {
                FillRule::NonZero => Op::Fill,
                FillRule::EvenOdd => Op::FillEvenOdd,
            });
            page.c.push(Op::Restore);
        }
        DrawPaint::Linear { stops, from, to } => {
            if stops.is_empty()
                || ![from.0, from.1, to.0, to.1].into_iter().all(f64::is_finite)
            {
                return;
            }
            page.c.push(Op::Save);
            page.c.extend(geo.iter().cloned());
            page.c.push(match fill_rule {
                FillRule::NonZero => Op::Clip,
                FillRule::EvenOdd => Op::ClipEvenOdd,
            });
            page.c.push(Op::EndPath);
            emit_diagram_linear_gradient(page, stops, *from, *to, aabb, group_opacity);
            page.c.push(Op::Restore);
        }
        DrawPaint::Radial { stops, center, radius } => {
            if stops.is_empty() || ![center.0, center.1, *radius].into_iter().all(f64::is_finite) {
                return;
            }
            page.c.push(Op::Save);
            page.c.extend(geo.iter().cloned());
            page.c.push(match fill_rule {
                FillRule::NonZero => Op::Clip,
                FillRule::EvenOdd => Op::ClipEvenOdd,
            });
            page.c.push(Op::EndPath);
            emit_diagram_radial_gradient(page, stops, *center, *radius, aabb, group_opacity);
            page.c.push(Op::Restore);
        }
    }
}

fn emit_diagram_stroke(page: &mut Page, geo: &[Op], st: &DrawStroke, scale: f64, group_opacity: f64) {
    if !st.width_pt.is_finite() || st.width_pt <= 0.0 {
        return;
    }
    let eff_a = scale_alpha(rgba_alpha(st.color), group_opacity);
    if eff_a == 0 {
        return;
    }
    let w = st.width_pt.max(0.25 / scale.max(1e-6));
    let (pattern, phase) = match dash_lengths_pt(&st.dash, w) {
        Some((lens, ph)) => {
            let clean: Vec<f64> = lens.into_iter().filter(|v| v.is_finite() && *v > 0.0).collect();
            let clean_ph = if ph.is_finite() { ph } else { 0.0 };
            if clean.is_empty() { (Vec::new(), 0.0) } else { (clean, clean_ph) }
        }
        None => (Vec::new(), 0.0),
    };
    let miter = if st.miter_limit.is_finite() { st.miter_limit.max(1.0) } else { 4.0 };
    let cap = match st.cap {
        LineCap::Butt => Cap::Butt,
        LineCap::Round => Cap::Round,
        LineCap::Square => Cap::Square,
    };
    let join = match st.join {
        LineJoin::Miter => Join::Miter,
        LineJoin::Round => Join::Round,
        LineJoin::Bevel => Join::Bevel,
    };

    page.c.extend([
        Op::Save,
        Op::StrokeRgb(rgba_rgb(st.color)),
        Op::LineWidth(w),
        Op::LineCap(cap),
        Op::LineJoin(join),
        Op::MiterLimit(miter),
        Op::Dash(pattern, phase),
    ]);
    push_diagram_alpha(page, 255, eff_a);
    page.c.extend(geo.iter().cloned());
    page.c.extend([Op::Stroke, Op::Restore]);
}

#[allow(clippy::too_many_arguments)]
fn emit_diagram_image<W: Write>(
    pdf: &mut Pdf<W>,
    page: &mut Page,
    doc: &Diagram,
    drawing_id: usize,
    media: MediaId,
    xf: &Affine2D,
    w_pt: f64,
    h_pt: f64,
    crop: [f64; 4],
    group_opacity: f64,
) -> io::Result<()> {
    let eff_a = scale_alpha(255, group_opacity);
    if eff_a == 0 {
        return Ok(());
    }
    let key = SHEET_DIAGRAM_MEDIA_KEY | (((drawing_id as u64) & 0xFFFF) << 32) | u64::from(media);
    let name = pdf.picture(page, key, || doc.media(media).map(|m| m.bytes.clone()))?;

    page.c.extend([Op::Save, Op::Transform(*xf)]);
    push_diagram_alpha(page, eff_a, 255);
    let Some(xobj_name) = name else {
        page.c.extend([
            Op::FillRgb([0.85, 0.86, 0.88]),
            Op::Rect(0.0, 0.0, w_pt, h_pt),
            Op::Fill,
            Op::Restore,
        ]);
        return Ok(());
    };
    let clamp_crop = |v: f64| if v.is_finite() { v.clamp(-10.0, 0.99) } else { 0.0 };
    let (l, t, r, b) = (clamp_crop(crop[0]), clamp_crop(crop[1]), clamp_crop(crop[2]), clamp_crop(crop[3]));
    let fw = w_pt / (1.0 - l - r).max(0.01);
    let fh = h_pt / (1.0 - t - b).max(0.01);
    let (x0, y0) = (-l * fw, -t * fh);
    page.c.extend([
        Op::Rect(0.0, 0.0, w_pt, h_pt),
        Op::Clip,
        Op::EndPath,
        Op::Transform([fw, 0.0, 0.0, -fh, x0, y0 + fh]),
        Op::XObject(xobj_name),
        Op::Restore,
    ]);
    Ok(())
}

fn sort_stops(stops: &[(f32, Rgba)]) -> Vec<(f64, [f64; 3], u8)> {
    let mut s: Vec<(f64, [f64; 3], u8)> = stops
        .iter()
        .filter(|(pos, _)| pos.is_finite())
        .map(|&(pos, col)| (f64::from(pos).clamp(0.0, 1.0), rgba_rgb(col), rgba_alpha(col)))
        .collect();
    s.sort_by(|a, b| a.0.total_cmp(&b.0));
    s
}

fn sample_stops(sorted: &[(f64, [f64; 3], u8)], t: f64) -> ([f64; 3], u8) {
    match sorted.iter().position(|x| x.0 >= t) {
        None => sorted.last().map_or(([0.0; 3], 255), |x| (x.1, x.2)),
        Some(0) => (sorted[0].1, sorted[0].2),
        Some(i) => {
            let a = sorted[i - 1];
            let b = sorted[i];
            let k = if b.0 > a.0 { (t - a.0) / (b.0 - a.0) } else { 1.0 };
            let rgb = [0, 1, 2].map(|j| a.1[j] + (b.1[j] - a.1[j]) * k);
            let alpha = (f64::from(a.2) + (f64::from(b.2) - f64::from(a.2)) * k)
                .round()
                .clamp(0.0, 255.0) as u8;
            (rgb, alpha)
        }
    }
}

fn emit_diagram_linear_gradient(
    page: &mut Page,
    stops: &[(f32, Rgba)],
    from: (f64, f64),
    to: (f64, f64),
    aabb: [f64; 4],
    group_opacity: f64,
) {
    let sorted = sort_stops(stops);
    if sorted.is_empty() {
        return;
    }
    let pad_x = (aabb[0] - 16.0, aabb[2] + 16.0);
    let pad_y = (aabb[1] - 16.0, aabb[3] + 16.0);
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let len = dx.hypot(dy);
    if len < 1e-9 {
        let (rgb, a) = sample_stops(&sorted, 1.0);
        let eff_a = scale_alpha(a, group_opacity);
        if eff_a > 0 {
            push_diagram_alpha(page, eff_a, 255);
            page.c.extend([
                Op::FillRgb(rgb),
                Op::Rect(pad_x.0, pad_y.0, pad_x.1 - pad_x.0, pad_y.1 - pad_y.0),
                Op::Fill,
            ]);
        }
        return;
    }
    let max_dx = (from.0 - pad_x.0).abs().max((from.0 - pad_x.1).abs());
    let max_dy = (from.1 - pad_y.0).abs().max((from.1 - pad_y.1).abs());
    let reach = (max_dx + max_dy + len).max(32.0) * 1.5;
    let (ux, uy, vx, vy) = (dx / len, dy / len, -dy / len, dx / len);
    let pt = |t: f64, side: f64| (from.0 + ux * t + vx * side, from.1 + uy * t + vy * side);
    let n = crate::diagram::GRADIENT_BANDS;
    let mut emit_strip = |t0: f64, t1: f64, rgb: [f64; 3], a: u8| {
        let eff_a = scale_alpha(a, group_opacity);
        if eff_a == 0 {
            return;
        }
        let p0 = pt(t0, -reach);
        let p1 = pt(t1, -reach);
        let p2 = pt(t1, reach);
        let p3 = pt(t0, reach);
        page.c.push(Op::Save);
        push_diagram_alpha(page, eff_a, 255);
        page.c.extend([
            Op::FillRgb(rgb),
            Op::MoveTo(p0.0, p0.1),
            Op::LineTo(p1.0, p1.1),
            Op::LineTo(p2.0, p2.1),
            Op::LineTo(p3.0, p3.1),
            Op::ClosePath,
            Op::Fill,
            Op::Restore,
        ]);
    };
    let (rgb0, a0) = sample_stops(&sorted, 0.0);
    emit_strip(-reach, 0.0, rgb0, a0);
    for i in 0..n {
        let f0 = i as f64 / n as f64;
        let f1 = (i + 1) as f64 / n as f64;
        let (rgb, a) = sample_stops(&sorted, (f0 + f1) * 0.5);
        let overlap = if i + 1 < n { 0.5 / n as f64 } else { 0.0 };
        emit_strip(f0 * len, (f1 + overlap) * len, rgb, a);
    }
    let (rgb1, a1) = sample_stops(&sorted, 1.0);
    emit_strip(len, len + reach, rgb1, a1);
}

fn emit_diagram_radial_gradient(
    page: &mut Page,
    stops: &[(f32, Rgba)],
    center: (f64, f64),
    radius: f64,
    aabb: [f64; 4],
    group_opacity: f64,
) {
    let sorted = sort_stops(stops);
    if sorted.is_empty() {
        return;
    }
    let pad_x = (aabb[0] - 16.0, aabb[2] + 16.0);
    let pad_y = (aabb[1] - 16.0, aabb[3] + 16.0);
    let (rgb_out, a_out) = sample_stops(&sorted, 1.0);
    let eff_out = scale_alpha(a_out, group_opacity);
    if eff_out > 0 {
        page.c.push(Op::Save);
        push_diagram_alpha(page, eff_out, 255);
        page.c.extend([
            Op::FillRgb(rgb_out),
            Op::Rect(pad_x.0, pad_y.0, pad_x.1 - pad_x.0, pad_y.1 - pad_y.0),
            Op::Fill,
            Op::Restore,
        ]);
    }
    if radius <= 1e-6 {
        return;
    }
    let n = crate::diagram::GRADIENT_BANDS;
    let k_bez = 0.552_284_749_830_793_6;
    for i in (0..n).rev() {
        let t = (i as f64 + 0.5) / n as f64;
        let r = radius * ((i + 1) as f64 / n as f64);
        let (rgb, a) = sample_stops(&sorted, t);
        let eff_a = scale_alpha(a, group_opacity);
        if eff_a == 0 {
            continue;
        }
        let c = r * k_bez;
        let (cx, cy) = center;
        page.c.push(Op::Save);
        push_diagram_alpha(page, eff_a, 255);
        page.c.extend([
            Op::FillRgb(rgb),
            Op::MoveTo(cx + r, cy),
            Op::CurveTo([cx + r, cy + c, cx + c, cy + r, cx, cy + r]),
            Op::CurveTo([cx - c, cy + r, cx - r, cy + c, cx - r, cy]),
            Op::CurveTo([cx - r, cy - c, cx - c, cy - r, cx, cy - r]),
            Op::CurveTo([cx + c, cy - r, cx + r, cy - c, cx + r, cy]),
            Op::ClosePath,
            Op::Fill,
            Op::Restore,
        ]);
    }
}

fn path(ops: &mut Vec<Op>, mut points: impl Iterator<Item = (f64, f64)>, fill: bool) {
    if let Some((x, y)) = points.next() {
        ops.push(Op::MoveTo(x, y));
        ops.extend(points.map(|(x, y)| Op::LineTo(x, y)));
        if fill {
            ops.extend([Op::ClosePath, Op::Fill]);
        } else {
            ops.push(Op::Stroke);
        }
    }
}

fn arc(x: f32, y: f32, r: f32, start: f32, end: f32) -> impl Iterator<Item = (f32, f32)> {
    let steps = if r == 0.0 { 1 } else { (((end - start).abs() / 0.05).ceil() as u32).clamp(1, 128) };
    (0..=steps).map(move |i| {
        let a = start + (end - start) * i as f32 / steps as f32;
        (x + r * a.sin(), y - r * a.cos())
    })
}
