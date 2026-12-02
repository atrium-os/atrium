//! Persistent page alignment guides and dynamic smart snapping
//! (`docs/spec/officina-diagram.md`).
//!
//! Provides:
//! - Bounded, invertible CRUD transactions for [`Page::guides`] (`add_guide_ops`,
//!   `move_guide_ops`, `remove_guide_ops`, `clear_guides_ops`),
//! - On-screen display-list lowering (`lower_page_guides`) as crisp cyan dashed
//!   hairlines (`#0EA5E9`, `0.6 pt`, dash `[4, 3]`) omitted when `DrawOptions::for_print`,
//! - Dynamic smart alignment & equal-spacing snapping (`compute_smart_guides`)
//!   against sibling 2D shapes and persistent page guides, bounded to
//!   [`MAX_GUIDE_CANDIDATES`].

use std::collections::HashSet;

use crate::draw::{DrawItem, DrawStroke};
use crate::geom::{apply, Affine2D, FillRule, PathStep};
use crate::model::{
    rgb, DashPattern, Diagram, Guide, GuideAxis, LineCap, LineJoin, Page, PageId, Rgba, ShapeId,
    ShapeKind, StructureKind, MAX_GUIDES_PER_PAGE,
};
use crate::ops::DiagramOp;
use crate::routing::shape_page_aabb;

/// Hard cap on sibling 2D shape candidates inspected per `compute_smart_guides` call.
pub const MAX_GUIDE_CANDIDATES: usize = 256;

/// On-screen guide hairline colour (`#0EA5E9`).
pub const GUIDE_COLOR: Rgba = rgb(0x0E, 0xA5, 0xE9);

/// On-screen guide hairline stroke width in points.
pub const GUIDE_WIDTH_PT: f64 = 0.6;

/// On-screen guide dash pattern (`[dash_pt, gap_pt]`).
pub const GUIDE_DASH_PT: [f64; 2] = [4.0, 3.0];

/// Sanity bound on finite guide coordinates in page inches.
const MAX_GUIDE_COORD_IN: f64 = 1e9;

/// Post-snap matching epsilon for emitting visual guide lines (inches).
const MATCH_EPS_IN: f64 = 1e-4;

/// Minimum positive gap width (inches) eligible for equal-spacing detection.
const MIN_SPACING_GAP_IN: f64 = 1e-3;

// ── Persistent page guide CRUD ops ───────────────────────────────────────────

/// Builds an atomic undoable transaction that adds a persistent [`Guide`] to `page_id`.
///
/// Returns `(new_guide_id, ops)`.
pub fn add_guide_ops(
    doc: &Diagram,
    page_id: PageId,
    axis: GuideAxis,
    pos_in: f64,
) -> Result<(u32, Vec<DiagramOp>), String> {
    let Some(page) = doc.page(page_id) else {
        return Err(format!("page {page_id} not found"));
    };
    if !pos_in.is_finite() || pos_in.abs() > MAX_GUIDE_COORD_IN {
        return Err("guide position must be finite and within bounds".into());
    }
    if page.guides.len() >= MAX_GUIDES_PER_PAGE {
        return Err(format!(
            "page {page_id} reached MAX_GUIDES_PER_PAGE ({MAX_GUIDES_PER_PAGE})"
        ));
    }
    let max_gid = page.guides.iter().map(|g| g.id).max().unwrap_or(0);
    let gid = doc.next_id.max(1).max(max_gid.saturating_add(1));
    let new_next = gid.saturating_add(1);
    let guide = Guide { id: gid, axis, pos_in };
    Ok((
        gid,
        vec![
            DiagramOp::SetNextId { next_id: new_next },
            DiagramOp::SetGuide { page_id, guide },
        ],
    ))
}

/// Builds an atomic undoable transaction moving an existing guide to `pos_in`.
pub fn move_guide_ops(
    doc: &Diagram,
    page_id: PageId,
    guide_id: u32,
    pos_in: f64,
) -> Result<Vec<DiagramOp>, String> {
    let Some(page) = doc.page(page_id) else {
        return Err(format!("page {page_id} not found"));
    };
    if !pos_in.is_finite() || pos_in.abs() > MAX_GUIDE_COORD_IN {
        return Err("guide position must be finite and within bounds".into());
    }
    let Some(existing) = page.guides.iter().find(|g| g.id == guide_id) else {
        return Err(format!("guide {guide_id} not found on page {page_id}"));
    };
    Ok(vec![DiagramOp::SetGuide {
        page_id,
        guide: Guide { id: guide_id, axis: existing.axis, pos_in },
    }])
}

/// Builds an atomic undoable transaction removing `guide_id` from `page_id`.
pub fn remove_guide_ops(
    doc: &Diagram,
    page_id: PageId,
    guide_id: u32,
) -> Result<Vec<DiagramOp>, String> {
    let Some(page) = doc.page(page_id) else {
        return Err(format!("page {page_id} not found"));
    };
    if !page.guides.iter().any(|g| g.id == guide_id) {
        return Err(format!("guide {guide_id} not found on page {page_id}"));
    }
    Ok(vec![DiagramOp::RemoveGuide { page_id, guide_id }])
}

/// Builds an atomic undoable transaction removing all persistent guides from `page_id`.
pub fn clear_guides_ops(doc: &Diagram, page_id: PageId) -> Result<Vec<DiagramOp>, String> {
    let Some(page) = doc.page(page_id) else {
        return Err(format!("page {page_id} not found"));
    };
    Ok(page
        .guides
        .iter()
        .map(|g| DiagramOp::RemoveGuide { page_id, guide_id: g.id })
        .collect())
}

// ── Display-list lowering for persistent page guides ─────────────────────────

/// Lowers `page.guides` into cyan dashed hairline [`DrawItem::Path`] entries.
///
/// Invoked by [`crate::draw::draw_page_in_viewport`] only when `!opts.for_print`,
/// so PDF/SVG/print exports omit guides automatically.
pub(crate) fn lower_page_guides(
    page: &Page,
    page_to_pt: &Affine2D,
    viewport_in: Option<[f64; 4]>,
    out: &mut Vec<DrawItem>,
) {
    let page_w = page.width_in.max(0.0);
    let page_h = page.height_in.max(0.0);
    let stroke = DrawStroke {
        color: GUIDE_COLOR,
        width_pt: GUIDE_WIDTH_PT,
        cap: LineCap::Butt,
        join: LineJoin::Miter,
        miter_limit: 4.0,
        dash: DashPattern::Custom(GUIDE_DASH_PT.to_vec(), 0.0),
    };

    for g in page.guides.iter().take(MAX_GUIDES_PER_PAGE) {
        if !g.pos_in.is_finite() || g.pos_in.abs() > MAX_GUIDE_COORD_IN {
            continue;
        }
        let ((x0, y0), (x1, y1)) = match g.axis {
            GuideAxis::Vertical => {
                if let Some(vp) = viewport_in {
                    if g.pos_in < vp[0] - 0.1 || g.pos_in > vp[2] + 0.1 {
                        continue;
                    }
                }
                ((g.pos_in, 0.0), (g.pos_in, page_h))
            }
            GuideAxis::Horizontal => {
                if let Some(vp) = viewport_in {
                    if g.pos_in < vp[1] - 0.1 || g.pos_in > vp[3] + 0.1 {
                        continue;
                    }
                }
                ((0.0, g.pos_in), (page_w, g.pos_in))
            }
        };
        let p0 = apply(page_to_pt, x0, y0);
        let p1 = apply(page_to_pt, x1, y1);
        if !p0.0.is_finite() || !p0.1.is_finite() || !p1.0.is_finite() || !p1.1.is_finite() {
            continue;
        }
        out.push(DrawItem::Path {
            shape_id: None,
            steps: vec![PathStep::MoveTo(p0.0, p0.1), PathStep::LineTo(p1.0, p1.1)],
            fill_rule: FillRule::NonZero,
            fill: None,
            stroke: Some(stroke.clone()),
        });
    }
}

// ── Dynamic Smart Alignment & Equal-Spacing Guides ───────────────────────────

/// Visual smart guide emitted by [`compute_smart_guides`] in Visio page inches (Y-up).
#[derive(Debug, Clone, PartialEq)]
pub enum GuideLine {
    /// Alignment hairline at `pos_in` spanning `[start_in, end_in]` on the orthogonal axis.
    /// - `Vertical`: vertical line at `x = pos_in`, `y` in `[start_in, end_in]`.
    /// - `Horizontal`: horizontal line at `y = pos_in`, `x` in `[start_in, end_in]`.
    Align {
        axis: GuideAxis,
        pos_in: f64,
        start_in: f64,
        end_in: f64,
    },
    /// Equal-spacing indicator highlighting two or more equal gaps of size `gap_in`.
    /// Each span is `(start_in, end_in, cross_pos_in)`:
    /// - `Horizontal`: horizontal gaps `(x0, x1, y_mid)` between side-by-side shapes.
    /// - `Vertical`: vertical gaps `(y0, y1, x_mid)` between stacked shapes.
    EqualSpacing {
        axis: GuideAxis,
        gap_in: f64,
        spans: Vec<(f64, f64, f64)>,
    },
}

/// Snapping adjustment and visual guide lines returned by [`compute_smart_guides`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SmartSnapResult {
    pub dx_in: f64,
    pub dy_in: f64,
    pub guides: Vec<GuideLine>,
}

/// Computes dynamic alignment and equal-spacing snap deltas and visual guides for a
/// moving selection whose provisional AABB is `candidate_bbox = [min_x, min_y, max_x, max_y]`
/// (Visio page-space inches, Y-up) within snap tolerance `tol_in`.
///
/// Inspects at most [`MAX_GUIDE_CANDIDATES`] visible, snappable sibling 2D shapes
/// (skipping moving shapes, connectors, guide shapes, and containers/swimlanes/lists)
/// plus up to [`MAX_GUIDES_PER_PAGE`] persistent `page.guides`.
pub fn compute_smart_guides(
    page: &Page,
    moving_ids: &[ShapeId],
    candidate_bbox: [f64; 4],
    tol_in: f64,
) -> SmartSnapResult {
    if !tol_in.is_finite()
        || tol_in <= 0.0
        || !candidate_bbox.iter().all(|v| v.is_finite())
    {
        return SmartSnapResult::default();
    }

    let cx0 = candidate_bbox[0].min(candidate_bbox[2]);
    let cx1 = candidate_bbox[0].max(candidate_bbox[2]);
    let cy0 = candidate_bbox[1].min(candidate_bbox[3]);
    let cy1 = candidate_bbox[1].max(candidate_bbox[3]);
    let cand = [cx0, cy0, cx1, cy1];

    let moving: HashSet<ShapeId> = moving_ids.iter().copied().collect();

    // Collect up to MAX_GUIDE_CANDIDATES sibling 2D shape AABBs.
    let mut siblings: Vec<[f64; 4]> = Vec::new();
    for &sid in &page.top_level {
        if siblings.len() >= MAX_GUIDE_CANDIDATES {
            break;
        }
        if moving.contains(&sid) {
            continue;
        }
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if s.is_1d || s.kind == ShapeKind::Guide {
            continue;
        }
        if matches!(
            s.structure.kind,
            StructureKind::Container { .. }
                | StructureKind::Swimlane { .. }
                | StructureKind::List { .. }
        ) {
            continue;
        }
        let (visible, _, snap, ..) = page.effective_layer_state(&s.layer_members);
        if !visible || !snap {
            continue;
        }
        let Some(aabb) = shape_page_aabb(page, sid) else {
            continue;
        };
        if !aabb.iter().all(|v| v.is_finite()) {
            continue;
        }
        siblings.push([
            aabb[0].min(aabb[2]),
            aabb[1].min(aabb[3]),
            aabb[0].max(aabb[2]),
            aabb[1].max(aabb[3]),
        ]);
    }

    let cand_x_anchors = [cx0, (cx0 + cx1) * 0.5, cx1];
    let cand_y_anchors = [cy0, (cy0 + cy1) * 0.5, cy1];

    let mut best_dx: Option<f64> = None;
    let mut best_dy: Option<f64> = None;

    // 1. Snap against persistent page guides.
    for g in page.guides.iter().take(MAX_GUIDES_PER_PAGE) {
        if !g.pos_in.is_finite() {
            continue;
        }
        match g.axis {
            GuideAxis::Vertical => {
                for &ax in &cand_x_anchors {
                    consider_delta(&mut best_dx, g.pos_in - ax, tol_in);
                }
            }
            GuideAxis::Horizontal => {
                for &ay in &cand_y_anchors {
                    consider_delta(&mut best_dy, g.pos_in - ay, tol_in);
                }
            }
        }
    }

    // 2. Snap against sibling 2D shape edges & centers.
    for sb in &siblings {
        let sx_anchors = [sb[0], (sb[0] + sb[2]) * 0.5, sb[2]];
        let sy_anchors = [sb[1], (sb[1] + sb[3]) * 0.5, sb[3]];
        for &ax in &cand_x_anchors {
            for &tx in &sx_anchors {
                consider_delta(&mut best_dx, tx - ax, tol_in);
            }
        }
        for &ay in &cand_y_anchors {
            for &ty in &sy_anchors {
                consider_delta(&mut best_dy, ty - ay, tol_in);
            }
        }
    }

    // 3. Snap against equal-spacing targets along X (Y-overlapping neighbors) and Y (X-overlapping).
    if let Some(eq_dx) = best_equal_spacing_delta(&siblings, cand, true, tol_in) {
        consider_delta(&mut best_dx, eq_dx, tol_in);
    }
    if let Some(eq_dy) = best_equal_spacing_delta(&siblings, cand, false, tol_in) {
        consider_delta(&mut best_dy, eq_dy, tol_in);
    }

    let dx_in = best_dx.unwrap_or(0.0);
    let dy_in = best_dy.unwrap_or(0.0);
    let snapped = [cx0 + dx_in, cy0 + dy_in, cx1 + dx_in, cy1 + dy_in];

    let mut guides = Vec::new();

    // 4. Emit merged visual alignment guides at the snapped position.
    let mut v_lines: Vec<(f64, f64, f64)> = Vec::new(); // (x, y_start, y_end)
    let mut h_lines: Vec<(f64, f64, f64)> = Vec::new(); // (y, x_start, x_end)

    let snap_x_anchors = [snapped[0], (snapped[0] + snapped[2]) * 0.5, snapped[2]];
    let snap_y_anchors = [snapped[1], (snapped[1] + snapped[3]) * 0.5, snapped[3]];
    let page_w = page.width_in.max(0.0);
    let page_h = page.height_in.max(0.0);

    for g in page.guides.iter().take(MAX_GUIDES_PER_PAGE) {
        if !g.pos_in.is_finite() {
            continue;
        }
        match g.axis {
            GuideAxis::Vertical => {
                if snap_x_anchors.iter().any(|&ax| (ax - g.pos_in).abs() <= MATCH_EPS_IN) {
                    merge_align_line(
                        &mut v_lines,
                        g.pos_in,
                        0.0_f64.min(snapped[1]),
                        page_h.max(snapped[3]),
                    );
                }
            }
            GuideAxis::Horizontal => {
                if snap_y_anchors.iter().any(|&ay| (ay - g.pos_in).abs() <= MATCH_EPS_IN) {
                    merge_align_line(
                        &mut h_lines,
                        g.pos_in,
                        0.0_f64.min(snapped[0]),
                        page_w.max(snapped[2]),
                    );
                }
            }
        }
    }

    for sb in &siblings {
        let sx_anchors = [sb[0], (sb[0] + sb[2]) * 0.5, sb[2]];
        let sy_anchors = [sb[1], (sb[1] + sb[3]) * 0.5, sb[3]];
        for &tx in &sx_anchors {
            if snap_x_anchors.iter().any(|&ax| (ax - tx).abs() <= MATCH_EPS_IN) {
                merge_align_line(&mut v_lines, tx, snapped[1].min(sb[1]), snapped[3].max(sb[3]));
            }
        }
        for &ty in &sy_anchors {
            if snap_y_anchors.iter().any(|&ay| (ay - ty).abs() <= MATCH_EPS_IN) {
                merge_align_line(&mut h_lines, ty, snapped[0].min(sb[0]), snapped[2].max(sb[2]));
            }
        }
    }

    for (pos_in, start_in, end_in) in v_lines {
        guides.push(GuideLine::Align {
            axis: GuideAxis::Vertical,
            pos_in,
            start_in,
            end_in,
        });
    }
    for (pos_in, start_in, end_in) in h_lines {
        guides.push(GuideLine::Align {
            axis: GuideAxis::Horizontal,
            pos_in,
            start_in,
            end_in,
        });
    }

    // 5. Emit equal-spacing indicators at the snapped position.
    if let Some(eq_h) = detect_equal_spacing(&siblings, snapped, true) {
        guides.push(eq_h);
    }
    if let Some(eq_v) = detect_equal_spacing(&siblings, snapped, false) {
        guides.push(eq_v);
    }

    SmartSnapResult { dx_in, dy_in, guides }
}

fn consider_delta(best: &mut Option<f64>, delta: f64, tol: f64) {
    if !delta.is_finite() || delta.abs() > tol {
        return;
    }
    match *best {
        None => *best = Some(delta),
        Some(prev) if delta.abs() < prev.abs() - 1e-9 => *best = Some(delta),
        _ => {}
    }
}

fn merge_align_line(lines: &mut Vec<(f64, f64, f64)>, pos: f64, start: f64, end: f64) {
    let lo = start.min(end);
    let hi = start.max(end);
    for entry in lines.iter_mut() {
        if (entry.0 - pos).abs() <= MATCH_EPS_IN {
            entry.1 = entry.1.min(lo);
            entry.2 = entry.2.max(hi);
            return;
        }
    }
    lines.push((pos, lo, hi));
}

/// Returns whether two 1D intervals `[a0, a1]` and `[b0, b1]` overlap on the cross axis.
fn intervals_overlap(a0: f64, a1: f64, b0: f64, b1: f64) -> bool {
    if (a1 - a0).abs() <= 1e-6 || (b1 - b0).abs() <= 1e-6 {
        a0 <= b1 + 1e-6 && a1 >= b0 - 1e-6
    } else {
        a1 > b0 + 1e-6 && a0 < b1 - 1e-6
    }
}

/// Returns the best equal-spacing snap delta along the primary axis (`horizontal = true` -> X,
/// `horizontal = false` -> Y) within `tol_in`.
fn best_equal_spacing_delta(
    siblings: &[[f64; 4]],
    cand: [f64; 4],
    horizontal: bool,
    tol_in: f64,
) -> Option<f64> {
    let (p0, p1, c0, c1) = if horizontal {
        (0usize, 2usize, 1usize, 3usize)
    } else {
        (1usize, 3usize, 0usize, 2usize)
    };
    let cand_lo = cand[p0];
    let cand_hi = cand[p1];
    let cand_size = cand_hi - cand_lo;

    let mut aligned: Vec<[f64; 4]> = siblings
        .iter()
        .copied()
        .filter(|sb| intervals_overlap(sb[c0], sb[c1], cand[c0], cand[c1]))
        .collect();
    if aligned.len() < 2 {
        return None;
    }
    aligned.sort_by(|a, b| a[p0].total_cmp(&b[p0]).then_with(|| a[p1].total_cmp(&b[p1])));

    let mut best: Option<f64> = None;

    // Case A: candidate sits between an immediate left neighbor `L` and right neighbor `R`.
    let mut left_idx: Option<usize> = None;
    let mut right_idx: Option<usize> = None;
    for (i, sb) in aligned.iter().enumerate() {
        if sb[p1] <= cand_lo + tol_in {
            left_idx = Some(i);
        }
        if right_idx.is_none() && sb[p0] >= cand_hi - tol_in {
            right_idx = Some(i);
        }
    }
    if let (Some(li), Some(ri)) = (left_idx, right_idx) {
        if li < ri {
            let l_end = aligned[li][p1];
            let r_start = aligned[ri][p0];
            let avail = r_start - l_end - cand_size;
            if avail > MIN_SPACING_GAP_IN * 2.0 {
                let target_lo = l_end + avail * 0.5;
                consider_delta(&mut best, target_lo - cand_lo, tol_in);
            }
        }
    }

    // Case B: candidate continues an existing gap `g` between an adjacent pair `(A, B)`.
    for pair in aligned.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let gap = b[p0] - a[p1];
        if gap <= MIN_SPACING_GAP_IN {
            continue;
        }
        // Candidate to the right of `b`: `[b.hi + gap, b.hi + gap + cand_size]`.
        let target_right_lo = b[p1] + gap;
        let d_right = target_right_lo - cand_lo;
        if d_right.abs() <= tol_in {
            let clear = !aligned.iter().any(|s| s[p0] < target_right_lo + cand_size - 1e-4 && s[p1] > b[p1] + 1e-4);
            if clear {
                consider_delta(&mut best, d_right, tol_in);
            }
        }
        // Candidate to the left of `a`: `[a.lo - gap - cand_size, a.lo - gap]`.
        let target_left_hi = a[p0] - gap;
        let d_left = target_left_hi - cand_hi;
        if d_left.abs() <= tol_in {
            let clear = !aligned.iter().any(|s| s[p1] > target_left_hi - cand_size + 1e-4 && s[p0] < a[p0] - 1e-4);
            if clear {
                consider_delta(&mut best, d_left, tol_in);
            }
        }
    }

    best
}

/// Detects equal-spacing spans involving the snapped candidate along the primary axis.
fn detect_equal_spacing(
    siblings: &[[f64; 4]],
    snapped: [f64; 4],
    horizontal: bool,
) -> Option<GuideLine> {
    let (p0, p1, c0, c1, axis) = if horizontal {
        (0usize, 2usize, 1usize, 3usize, GuideAxis::Horizontal)
    } else {
        (1usize, 3usize, 0usize, 2usize, GuideAxis::Vertical)
    };

    let mut items: Vec<([f64; 4], bool)> = siblings
        .iter()
        .copied()
        .filter(|sb| intervals_overlap(sb[c0], sb[c1], snapped[c0], snapped[c1]))
        .map(|sb| (sb, false))
        .collect();
    if items.len() < 2 {
        return None;
    }
    items.push((snapped, true));
    items.sort_by(|a, b| a.0[p0].total_cmp(&b.0[p0]).then_with(|| a.0[p1].total_cmp(&b.0[p1])));

    // Compute consecutive non-overlapping gaps.
    struct GapSeg {
        gap: f64,
        start: f64,
        end: f64,
        cross: f64,
        touches_cand: bool,
    }

    let mut gaps: Vec<GapSeg> = Vec::new();
    for pair in items.windows(2) {
        let (a, a_cand) = pair[0];
        let (b, b_cand) = pair[1];
        let gap = b[p0] - a[p1];
        if gap <= MIN_SPACING_GAP_IN {
            continue;
        }
        let ov_lo = a[c0].max(b[c0]);
        let ov_hi = a[c1].min(b[c1]);
        let cross = if ov_hi >= ov_lo {
            (ov_lo + ov_hi) * 0.5
        } else {
            ((a[c0] + a[c1]) + (b[c0] + b[c1])) * 0.25
        };
        gaps.push(GapSeg {
            gap,
            start: a[p1],
            end: b[p0],
            cross,
            touches_cand: a_cand || b_cand,
        });
    }

    if gaps.len() < 2 {
        return None;
    }

    // Find a gap touching the snapped candidate that matches at least one other gap.
    for cand_gap in gaps.iter().filter(|g| g.touches_cand) {
        let matching: Vec<(f64, f64, f64)> = gaps
            .iter()
            .filter(|g| (g.gap - cand_gap.gap).abs() <= MATCH_EPS_IN)
            .map(|g| (g.start, g.end, g.cross))
            .collect();
        if matching.len() >= 2 {
            return Some(GuideLine::EqualSpacing {
                axis,
                gap_in: cand_gap.gap,
                spans: matching,
            });
        }
    }

    None
}
