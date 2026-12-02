//! Freehand cubic Bézier curve fitting (Ramer-Douglas-Peucker simplification +
//! Philip Schneider least-squares cubic fitting) and interactive vertex/handle
//! path editing (`MoveTo`/`LineTo`/`RelMoveTo`/`RelLineTo`/`RelCubBezTo`/
//! `RelQuadBezTo`) emitting atomic undoable [`DiagramOp`]s.

use std::fmt;

use crate::geom::{apply, invert, CLOSE_TOL_IN};
use crate::model::{
    default_box_ports, Diagram, Fill, GeomRow, GeomSection, Page, Shape, ShapeId, ShapeStyle,
    Stroke, Xform2D, MAX_GEOM_ROWS,
};
use crate::ops::DiagramOp;
use crate::routing::shape_page_affine;
use crate::shapesheet::resolve_geoms;

/// Hard ceiling on raw points accepted for freehand curve fitting.
pub const MAX_FREEHAND_POINTS: usize = 16_384;

/// Default RDP pre-simplification tolerance in inches (removes micro-jitter
/// and collapses collinear runs without distorting smooth curves).
const DEFAULT_RDP_EPS_IN: f64 = 0.0025;
/// Default Schneider cubic Bézier maximum fit error in inches.
const DEFAULT_FIT_TOL_IN: f64 = 0.012;
/// Maximum deviation from chord (inches) to collapse a cubic into a clean `LineTo`.
const STRAIGHT_RUN_TOL_IN: f64 = 0.0015;
/// Cosine threshold for detecting sharp corner breaks (~55° turn).
const CORNER_COS_THRESHOLD: f64 = 0.57;
/// Maximum recursive subdivisions in Schneider's fitter.
const MAX_FIT_DEPTH: u8 = 14;
/// Maximum Newton-Raphson reparameterization iterations per candidate cubic.
const MAX_NR_ITERS: usize = 4;
/// Coordinate magnitude ceiling preventing intermediate square overflows.
const MAX_COORD_ABS: f64 = 1e9;

/// Which editable point of a geometry row a [`PathVertex`] represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandleKind {
    /// Endpoint anchor `(x, y)` of a `MoveTo`/`LineTo`/`Rel*` row.
    Anchor,
    /// First cubic control point `(a, b)` of `RelCubBezTo`, or quadratic control
    /// point `(a, b)` of `RelQuadBezTo`.
    Ctrl1,
    /// Second cubic control point `(c, d)` of `RelCubBezTo`.
    Ctrl2,
}

/// One editable vertex or Bézier control handle on a shape, in page-space inches.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathVertex {
    pub sec_ix: u32,
    pub row_ix: usize,
    pub handle: HandleKind,
    pub page_pos: (f64, f64),
}

impl PathVertex {
    #[inline]
    pub fn is_control(&self) -> bool {
        !matches!(self.handle, HandleKind::Anchor)
    }
}

/// One fitted cubic Bézier segment in page coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CubicSeg {
    pub p0: (f64, f64),
    pub p1: (f64, f64),
    pub p2: (f64, f64),
    pub p3: (f64, f64),
}

impl CubicSeg {
    /// Evaluates the cubic Bézier at parameter `t in [0, 1]`.
    pub fn eval(&self, t: f64) -> (f64, f64) {
        let mt = 1.0 - t;
        let mt2 = mt * mt;
        let t2 = t * t;
        let b0 = mt2 * mt;
        let b1 = 3.0 * mt2 * t;
        let b2 = 3.0 * mt * t2;
        let b3 = t2 * t;
        (
            b0 * self.p0.0 + b1 * self.p1.0 + b2 * self.p2.0 + b3 * self.p3.0,
            b0 * self.p0.1 + b1 * self.p1.1 + b2 * self.p2.1 + b3 * self.p3.1,
        )
    }

    /// Returns `true` when `p1` and `p2` lie cleanly on the chord `p0 -> p3`.
    pub fn is_effectively_straight(&self, tol: f64) -> bool {
        let dx = self.p3.0 - self.p0.0;
        let dy = self.p3.1 - self.p0.1;
        let len2 = dx * dx + dy * dy;
        if len2 < 1e-18 {
            return true;
        }
        let len = len2.sqrt();
        for &c in &[self.p1, self.p2] {
            let perp = ((c.0 - self.p0.0) * dy - (c.1 - self.p0.1) * dx).abs() / len;
            let proj = ((c.0 - self.p0.0) * dx + (c.1 - self.p0.1) * dy) / len2;
            if perp > tol || !(-0.05..=1.05).contains(&proj) {
                return false;
            }
        }
        true
    }
}

/// Bounded failure modes for freehand fitting and vertex editing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathEditError {
    InvalidPage,
    ShapeNotFound(ShapeId),
    SectionNotFound(u32),
    RowOutOfBounds(usize),
    UnsupportedRow,
    InsufficientPoints,
    TooManyPoints,
    TooManyRows,
    NonFiniteInput,
    SingularTransform,
    CannotDeleteVertex,
}

impl fmt::Display for PathEditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathEditError::InvalidPage => write!(f, "page index out of range"),
            PathEditError::ShapeNotFound(id) => write!(f, "shape {id} not found"),
            PathEditError::SectionNotFound(ix) => write!(f, "geometry section {ix} not found"),
            PathEditError::RowOutOfBounds(ix) => write!(f, "geometry row {ix} out of bounds"),
            PathEditError::UnsupportedRow => write!(f, "geometry row does not support this handle edit"),
            PathEditError::InsufficientPoints => write!(f, "at least 2 distinct points required"),
            PathEditError::TooManyPoints => {
                write!(f, "freehand input exceeds MAX_FREEHAND_POINTS ({MAX_FREEHAND_POINTS})")
            }
            PathEditError::TooManyRows => {
                write!(f, "geometry section exceeds MAX_GEOM_ROWS ({MAX_GEOM_ROWS})")
            }
            PathEditError::NonFiniteInput => write!(f, "input contains non-finite coordinates"),
            PathEditError::SingularTransform => write!(f, "shape has a singular or zero-size transform"),
            PathEditError::CannotDeleteVertex => {
                write!(f, "cannot delete vertex without degenerating subpath")
            }
        }
    }
}

impl std::error::Error for PathEditError {}

// ── Freehand Ramer-Douglas-Peucker + Schneider Cubic Bézier Fitting ──────────

/// Iterative (stack-safe) Ramer-Douglas-Peucker polyline simplification.
pub fn rdp_simplify(pts: &[(f64, f64)], eps: f64) -> Vec<(f64, f64)> {
    let n = pts.len();
    if n <= 2 || !eps.is_finite() || eps <= 0.0 {
        return pts.to_vec();
    }
    let eps2 = eps * eps;
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;

    let mut stack = vec![(0usize, n - 1)];
    while let Some((lo, hi)) = stack.pop() {
        if hi <= lo + 1 {
            continue;
        }
        let a = pts[lo];
        let b = pts[hi];
        let mut best_idx = lo;
        let mut best_d2 = -1.0f64;
        for (i, &p) in pts.iter().enumerate().take(hi).skip(lo + 1) {
            let d2 = point_seg_dist_sq(p, a, b);
            if d2 > best_d2 {
                best_d2 = d2;
                best_idx = i;
            }
        }
        if best_d2 > eps2 {
            keep[best_idx] = true;
            stack.push((lo, best_idx));
            stack.push((best_idx, hi));
        }
    }

    let mut out = Vec::with_capacity(n);
    for (i, &p) in pts.iter().enumerate() {
        if keep[i] {
            out.push(p);
        }
    }
    out
}

/// Fits a sequence of cubic Bézier segments to `pts` using corner detection +
/// Philip Schneider's least-squares cubic Bézier fitter with Newton-Raphson
/// reparameterization.
pub fn fit_cubic_beziers(pts: &[(f64, f64)], error_tol: f64) -> Vec<CubicSeg> {
    if pts.len() < 2 {
        return Vec::new();
    }
    let tol = if error_tol.is_finite() && error_tol > 1e-6 {
        error_tol
    } else {
        DEFAULT_FIT_TOL_IN
    };
    let error_sq = tol * tol;

    // Split at sharp corners so corners remain crisp rather than rounded.
    let mut split_indices = vec![0usize];
    if pts.len() >= 3 {
        for i in 1..(pts.len() - 1) {
            let v0 = sub(pts[i], pts[i - 1]);
            let v1 = sub(pts[i + 1], pts[i]);
            let l0 = hypot(v0);
            let l1 = hypot(v1);
            if l0 > 1e-9 && l1 > 1e-9 {
                let cos_ang = dot(v0, v1) / (l0 * l1);
                if cos_ang < CORNER_COS_THRESHOLD {
                    split_indices.push(i);
                }
            }
        }
    }
    split_indices.push(pts.len() - 1);

    let is_closed_loop = pts.len() >= 4
        && hypot(sub(pts[0], pts[pts.len() - 1])) <= CLOSE_TOL_IN
        && split_indices.len() == 2;

    let mut out = Vec::new();
    for w in split_indices.windows(2) {
        let slice = &pts[w[0]..=w[1]];
        if slice.len() < 2 {
            continue;
        }
        if slice.len() == 2 {
            out.push(straight_cubic(slice[0], slice[1]));
            continue;
        }
        let (t1, t2) = if is_closed_loop {
            // Smooth wrap-around tangent at closed loop seam.
            let seam = normalize(sub(slice[1], slice[slice.len() - 2]));
            let t1 = if hypot(seam) > 0.5 {
                seam
            } else {
                normalize(sub(slice[1], slice[0]))
            };
            (t1, neg(t1))
        } else {
            let t1 = normalize(sub(slice[1], slice[0]));
            let t2 = normalize(sub(slice[slice.len() - 2], slice[slice.len() - 1]));
            (t1, t2)
        };
        fit_cubic_recursive(slice, t1, t2, error_sq, 0, &mut out);
    }
    out
}

/// Fits a freehand point stream `pts_in` (page-space inches) into a clean vector
/// `Shape` with `MoveTo` + `RelCubBezTo` (and `LineTo` for straight runs),
/// returning `(new_shape_id, atomic_undoable_ops)`.
pub fn fit_freehand_to_shape_ops(
    doc: &Diagram,
    page_idx: usize,
    pts_in: &[(f64, f64)],
    closed: bool,
    stroke: Stroke,
    fill: Fill,
) -> Result<(ShapeId, Vec<DiagramOp>), PathEditError> {
    let page = doc.pages.get(page_idx).ok_or(PathEditError::InvalidPage)?;
    if pts_in.len() > MAX_FREEHAND_POINTS {
        return Err(PathEditError::TooManyPoints);
    }
    for &(x, y) in pts_in {
        if !x.is_finite() || !y.is_finite() || x.abs() > MAX_COORD_ABS || y.abs() > MAX_COORD_ABS {
            return Err(PathEditError::NonFiniteInput);
        }
    }

    // Deduplicate consecutive near-identical samples.
    let mut dedup: Vec<(f64, f64)> = Vec::with_capacity(pts_in.len());
    for &p in pts_in {
        if dedup
            .last()
            .map_or(true, |&prev| hypot(sub(p, prev)) > 1e-6)
        {
            dedup.push(p);
        }
    }
    if dedup.len() < 2 {
        return Err(PathEditError::InsufficientPoints);
    }

    // Close loop explicitly if requested (requires >= 3 distinct vertices + closing seam).
    if closed {
        let first = dedup[0];
        let last = dedup[dedup.len() - 1];
        if hypot(sub(first, last)) > CLOSE_TOL_IN {
            dedup.push(first);
        }
        if dedup.len() < 4 {
            return Err(PathEditError::InsufficientPoints);
        }
    }

    // Simplify micro-jitter & collinear runs, then fit cubics.
    let simplified = if closed && dedup.len() > 4 {
        // Run RDP on two halves so closed rings (e.g. circles where start == end)
        // don't collapse to a degenerate chord between identical endpoints.
        let mid_idx = dedup.len() / 2;
        let mut first_half = rdp_simplify(&dedup[..=mid_idx], DEFAULT_RDP_EPS_IN);
        let second_half = rdp_simplify(&dedup[mid_idx..], DEFAULT_RDP_EPS_IN);
        if second_half.len() > 1 {
            first_half.extend_from_slice(&second_half[1..]);
        }
        first_half
    } else {
        rdp_simplify(&dedup, DEFAULT_RDP_EPS_IN)
    };

    if simplified.len() < 2 {
        return Err(PathEditError::InsufficientPoints);
    }

    let segs = fit_cubic_beziers(&simplified, DEFAULT_FIT_TOL_IN);
    if segs.is_empty() {
        return Err(PathEditError::InsufficientPoints);
    }
    if segs.len() + 1 > MAX_GEOM_ROWS {
        return Err(PathEditError::TooManyRows);
    }

    // Compute tight bounding box across all anchors and control points.
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for seg in &segs {
        for &(x, y) in &[seg.p0, seg.p1, seg.p2, seg.p3] {
            if !x.is_finite() || !y.is_finite() {
                return Err(PathEditError::NonFiniteInput);
            }
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }

    let w = (max_x - min_x).max(1e-4);
    let h = (max_y - min_y).max(1e-4);

    let mut rows: Vec<GeomRow> = Vec::with_capacity(segs.len() + 1);
    let start = segs[0].p0;
    rows.push(GeomRow::MoveTo {
        x: start.0 - min_x,
        y: start.1 - min_y,
    });

    for seg in &segs {
        if seg.is_effectively_straight(STRAIGHT_RUN_TOL_IN) {
            rows.push(GeomRow::LineTo {
                x: seg.p3.0 - min_x,
                y: seg.p3.1 - min_y,
            });
        } else {
            rows.push(GeomRow::RelCubBezTo {
                x: (seg.p3.0 - min_x) / w,
                y: (seg.p3.1 - min_y) / h,
                a: (seg.p1.0 - min_x) / w,
                b: (seg.p1.1 - min_y) / h,
                c: (seg.p2.0 - min_x) / w,
                d: (seg.p2.1 - min_y) / h,
            });
        }
    }

    let sid = doc.next_id.max(1);
    let next_id = sid.saturating_add(1);
    let mut shape = Shape::new_rect(sid, min_x, min_y, w, h);
    shape.name = format!("Freehand.{sid}");
    shape.xform = Xform2D::rect(min_x, min_y, w, h);
    shape.geoms = vec![GeomSection {
        ix: 0,
        no_fill: !closed || matches!(fill, Fill::None),
        no_line: false,
        rows,
        ..Default::default()
    }];
    shape.style = ShapeStyle {
        fill: Some(if closed { fill } else { Fill::None }),
        stroke: Some(stroke),
        ..Default::default()
    };
    shape.connection_points = default_box_ports(w, h);

    let ops = vec![
        DiagramOp::SetNextId { next_id },
        DiagramOp::InsertShape {
            page_id: page.id,
            shape: Box::new(shape),
            parent: None,
            z_index: page.top_level.len(),
        },
    ];
    Ok((sid, ops))
}

fn fit_cubic_recursive(
    d: &[(f64, f64)],
    t_hat1: (f64, f64),
    t_hat2: (f64, f64),
    error_sq: f64,
    depth: u8,
    out: &mut Vec<CubicSeg>,
) {
    let n = d.len();
    if n == 2 {
        out.push(straight_cubic(d[0], d[1]));
        return;
    }

    let mut u = chord_length_parameterize(d);
    let mut bez = generate_bezier(d, &u, t_hat1, t_hat2);
    let (mut max_err, mut split) = compute_max_error(d, &bez, &u);
    if max_err < error_sq {
        out.push(bez);
        return;
    }

    // Try Newton-Raphson reparameterization when error is moderately above tolerance.
    if max_err < 16.0 * error_sq {
        for _ in 0..MAX_NR_ITERS {
            reparameterize(d, &mut u, &bez);
            bez = generate_bezier(d, &u, t_hat1, t_hat2);
            let (err, sp) = compute_max_error(d, &bez, &u);
            max_err = err;
            split = sp;
            if max_err < error_sq {
                out.push(bez);
                return;
            }
        }
    }

    // Stop splitting at recursion cap or when subarray cannot split meaningfully.
    if depth >= MAX_FIT_DEPTH || split == 0 || split >= n - 1 {
        out.push(bez);
        return;
    }

    let t_center = compute_center_tangent(d, split);
    fit_cubic_recursive(&d[..=split], t_hat1, t_center, error_sq, depth + 1, out);
    fit_cubic_recursive(&d[split..], neg(t_center), t_hat2, error_sq, depth + 1, out);
}

fn straight_cubic(p0: (f64, f64), p3: (f64, f64)) -> CubicSeg {
    let p1 = (p0.0 + (p3.0 - p0.0) / 3.0, p0.1 + (p3.1 - p0.1) / 3.0);
    let p2 = (p0.0 + (p3.0 - p0.0) * (2.0 / 3.0), p0.1 + (p3.1 - p0.1) * (2.0 / 3.0));
    CubicSeg { p0, p1, p2, p3 }
}

fn chord_length_parameterize(d: &[(f64, f64)]) -> Vec<f64> {
    let n = d.len();
    let mut u = vec![0.0f64; n];
    for i in 1..n {
        u[i] = u[i - 1] + hypot(sub(d[i], d[i - 1]));
    }
    let total = u[n - 1];
    if total > 1e-12 {
        for v in &mut u {
            *v /= total;
        }
    } else if n > 1 {
        let denom = (n - 1) as f64;
        for (i, v) in u.iter_mut().enumerate() {
            *v = i as f64 / denom;
        }
    }
    u[0] = 0.0;
    u[n - 1] = 1.0;
    u
}

fn generate_bezier(
    d: &[(f64, f64)],
    u: &[f64],
    t_hat1: (f64, f64),
    t_hat2: (f64, f64),
) -> CubicSeg {
    let p0 = d[0];
    let p3 = d[d.len() - 1];
    let mut c00 = 0.0;
    let mut c01 = 0.0;
    let mut c11 = 0.0;
    let mut x0 = 0.0;
    let mut x1 = 0.0;

    for (pt, &t) in d.iter().zip(u.iter()) {
        let mt = 1.0 - t;
        let b0 = mt * mt * mt;
        let b1 = 3.0 * mt * mt * t;
        let b2 = 3.0 * mt * t * t;
        let b3 = t * t * t;

        let a0 = scale(t_hat1, b1);
        let a1 = scale(t_hat2, b2);

        c00 += dot(a0, a0);
        c01 += dot(a0, a1);
        c11 += dot(a1, a1);

        let base = add(scale(p0, b0 + b1), scale(p3, b2 + b3));
        let diff = sub(*pt, base);
        x0 += dot(a0, diff);
        x1 += dot(a1, diff);
    }

    let det_c0_c1 = c00 * c11 - c01 * c01;
    let det_c0_x = c00 * x1 - c01 * x0;
    let det_x_c1 = x0 * c11 - x1 * c01;

    let (alpha_l, alpha_r) = if det_c0_c1.abs() < 1e-12 {
        (0.0, 0.0)
    } else {
        (det_x_c1 / det_c0_c1, det_c0_x / det_c0_c1)
    };

    let seg_len = hypot(sub(p3, p0));
    let eps = 1e-6 * seg_len;
    let (al, ar) = if !alpha_l.is_finite()
        || !alpha_r.is_finite()
        || alpha_l < eps
        || alpha_r < eps
        || alpha_l > seg_len * 4.0
        || alpha_r > seg_len * 4.0
    {
        let fallback = seg_len / 3.0;
        (fallback, fallback)
    } else {
        (alpha_l, alpha_r)
    };

    CubicSeg {
        p0,
        p1: add(p0, scale(t_hat1, al)),
        p2: add(p3, scale(t_hat2, ar)),
        p3,
    }
}

fn reparameterize(d: &[(f64, f64)], u: &mut [f64], bez: &CubicSeg) {
    let n = d.len();
    for i in 1..(n - 1) {
        let t = u[i];
        let q = bez.eval(t);
        let q1 = eval_deriv1(bez, t);
        let q2 = eval_deriv2(bez, t);
        let diff = sub(q, d[i]);
        let num = dot(diff, q1);
        let den = dot(q1, q1) + dot(diff, q2);
        if den.abs() > 1e-12 {
            let next = (t - num / den).clamp(0.0, 1.0);
            if next.is_finite() {
                u[i] = next;
            }
        }
    }
}

fn eval_deriv1(b: &CubicSeg, t: f64) -> (f64, f64) {
    let mt = 1.0 - t;
    let d0 = scale(sub(b.p1, b.p0), 3.0 * mt * mt);
    let d1 = scale(sub(b.p2, b.p1), 6.0 * mt * t);
    let d2 = scale(sub(b.p3, b.p2), 3.0 * t * t);
    add(add(d0, d1), d2)
}

fn eval_deriv2(b: &CubicSeg, t: f64) -> (f64, f64) {
    let mt = 1.0 - t;
    let a = add(sub(b.p2, scale(b.p1, 2.0)), b.p0);
    let c = add(sub(b.p3, scale(b.p2, 2.0)), b.p1);
    add(scale(a, 6.0 * mt), scale(c, 6.0 * t))
}

fn compute_max_error(d: &[(f64, f64)], bez: &CubicSeg, u: &[f64]) -> (f64, usize) {
    let mut max_dist_sq = 0.0;
    let mut split = d.len() / 2;
    for i in 1..(d.len() - 1) {
        let p = bez.eval(u[i]);
        let diff = sub(p, d[i]);
        let dist_sq = dot(diff, diff);
        if dist_sq >= max_dist_sq {
            max_dist_sq = dist_sq;
            split = i;
        }
    }
    (max_dist_sq, split)
}

fn compute_center_tangent(d: &[(f64, f64)], center: usize) -> (f64, f64) {
    let v1 = sub(d[center - 1], d[center]);
    let v2 = sub(d[center], d[center + 1]);
    let avg = add(v1, v2);
    if hypot(avg) > 1e-12 {
        normalize(avg)
    } else if hypot(v1) > 1e-12 {
        normalize(v1)
    } else {
        (1.0, 0.0)
    }
}

// ── Interactive Vertex Path Editing ──────────────────────────────────────────

/// Extracts all editable anchors and Bézier control points of `shape_id` on
/// `page` in page-space inches.
pub fn extract_editable_vertices(page: &Page, shape_id: ShapeId) -> Vec<PathVertex> {
    let Some(shape) = page.shape(shape_id) else {
        return Vec::new();
    };
    let Some(m) = shape_page_affine(page, shape_id) else {
        return Vec::new();
    };
    let w = shape.xform.width;
    let h = shape.xform.height;
    if !w.is_finite() || !h.is_finite() {
        return Vec::new();
    }

    let mut out = Vec::new();
    for sec in &shape.geoms {
        if sec.del || sec.no_show {
            continue;
        }
        for (row_ix, row) in sec.rows.iter().enumerate() {
            match *row {
                GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => {
                    if x.is_finite() && y.is_finite() {
                        out.push(PathVertex {
                            sec_ix: sec.ix,
                            row_ix,
                            handle: HandleKind::Anchor,
                            page_pos: apply(&m, x, y),
                        });
                    }
                }
                GeomRow::RelMoveTo { x, y } | GeomRow::RelLineTo { x, y } => {
                    if x.is_finite() && y.is_finite() {
                        out.push(PathVertex {
                            sec_ix: sec.ix,
                            row_ix,
                            handle: HandleKind::Anchor,
                            page_pos: apply(&m, x * w, y * h),
                        });
                    }
                }
                GeomRow::RelCubBezTo { x, y, a, b, c, d } => {
                    if a.is_finite() && b.is_finite() {
                        out.push(PathVertex {
                            sec_ix: sec.ix,
                            row_ix,
                            handle: HandleKind::Ctrl1,
                            page_pos: apply(&m, a * w, b * h),
                        });
                    }
                    if c.is_finite() && d.is_finite() {
                        out.push(PathVertex {
                            sec_ix: sec.ix,
                            row_ix,
                            handle: HandleKind::Ctrl2,
                            page_pos: apply(&m, c * w, d * h),
                        });
                    }
                    if x.is_finite() && y.is_finite() {
                        out.push(PathVertex {
                            sec_ix: sec.ix,
                            row_ix,
                            handle: HandleKind::Anchor,
                            page_pos: apply(&m, x * w, y * h),
                        });
                    }
                }
                GeomRow::RelQuadBezTo { x, y, a, b } => {
                    if a.is_finite() && b.is_finite() {
                        out.push(PathVertex {
                            sec_ix: sec.ix,
                            row_ix,
                            handle: HandleKind::Ctrl1,
                            page_pos: apply(&m, a * w, b * h),
                        });
                    }
                    if x.is_finite() && y.is_finite() {
                        out.push(PathVertex {
                            sec_ix: sec.ix,
                            row_ix,
                            handle: HandleKind::Anchor,
                            page_pos: apply(&m, x * w, y * h),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Moves a single anchor or Bézier control handle on `shape_id` to `new_page_pt`,
/// returning an atomic undoable `Vec<DiagramOp>`.
///
/// When moving the opening or closing anchor of a closed subpath, the matching
/// seam anchor is kept synchronized so closed polygons stay closed.
pub fn move_vertex_ops(
    doc: &Diagram,
    page_idx: usize,
    shape_id: ShapeId,
    sec_ix: u32,
    row_ix: usize,
    handle_kind: HandleKind,
    new_page_pt: (f64, f64),
) -> Result<Vec<DiagramOp>, PathEditError> {
    if !new_page_pt.0.is_finite()
        || !new_page_pt.1.is_finite()
        || new_page_pt.0.abs() > MAX_COORD_ABS
        || new_page_pt.1.abs() > MAX_COORD_ABS
    {
        return Err(PathEditError::NonFiniteInput);
    }
    let page = doc.pages.get(page_idx).ok_or(PathEditError::InvalidPage)?;
    let orig = page
        .shape(shape_id)
        .ok_or(PathEditError::ShapeNotFound(shape_id))?;
    let m = shape_page_affine(page, shape_id).ok_or(PathEditError::ShapeNotFound(shape_id))?;
    let inv = invert(&m).ok_or(PathEditError::SingularTransform)?;
    let (lx, ly) = apply(&inv, new_page_pt.0, new_page_pt.1);
    if !lx.is_finite() || !ly.is_finite() {
        return Err(PathEditError::NonFiniteInput);
    }

    let mut updated = orig.clone();
    ensure_local_geoms(doc, &mut updated);
    let w = updated.xform.width;
    let h = updated.xform.height;

    let sec = updated
        .geoms
        .iter_mut()
        .find(|g| g.ix == sec_ix && !g.del)
        .ok_or(PathEditError::SectionNotFound(sec_ix))?;
    if row_ix >= sec.rows.len() {
        return Err(PathEditError::RowOutOfBounds(row_ix));
    }

    // Check if this row is a seam of a closed subpath before modifying it.
    let seam_partner = if handle_kind == HandleKind::Anchor {
        find_closed_seam_partner(&sec.rows, row_ix, w, h)
    } else {
        None
    };

    apply_handle_move(&mut sec.rows[row_ix], handle_kind, lx, ly, w, h)?;

    if let Some(partner_ix) = seam_partner {
        if partner_ix != row_ix && partner_ix < sec.rows.len() {
            apply_handle_move(&mut sec.rows[partner_ix], HandleKind::Anchor, lx, ly, w, h)?;
        }
    }

    Ok(vec![DiagramOp::SetShape {
        page_id: page.id,
        shape: Box::new(updated),
    }])
}

/// Inserts a new vertex at `page_pt` directly after `after_row_ix` in geometry
/// section `sec_ix` of `shape_id`, returning an atomic undoable `Vec<DiagramOp>`.
pub fn insert_vertex_ops(
    doc: &Diagram,
    page_idx: usize,
    shape_id: ShapeId,
    sec_ix: u32,
    after_row_ix: usize,
    page_pt: (f64, f64),
) -> Result<Vec<DiagramOp>, PathEditError> {
    if !page_pt.0.is_finite()
        || !page_pt.1.is_finite()
        || page_pt.0.abs() > MAX_COORD_ABS
        || page_pt.1.abs() > MAX_COORD_ABS
    {
        return Err(PathEditError::NonFiniteInput);
    }
    let page = doc.pages.get(page_idx).ok_or(PathEditError::InvalidPage)?;
    let orig = page
        .shape(shape_id)
        .ok_or(PathEditError::ShapeNotFound(shape_id))?;
    let m = shape_page_affine(page, shape_id).ok_or(PathEditError::ShapeNotFound(shape_id))?;
    let inv = invert(&m).ok_or(PathEditError::SingularTransform)?;
    let (lx, ly) = apply(&inv, page_pt.0, page_pt.1);
    if !lx.is_finite() || !ly.is_finite() {
        return Err(PathEditError::NonFiniteInput);
    }

    let mut updated = orig.clone();
    ensure_local_geoms(doc, &mut updated);
    let w = updated.xform.width;
    let h = updated.xform.height;

    let sec = updated
        .geoms
        .iter_mut()
        .find(|g| g.ix == sec_ix && !g.del)
        .ok_or(PathEditError::SectionNotFound(sec_ix))?;
    if after_row_ix >= sec.rows.len() {
        return Err(PathEditError::RowOutOfBounds(after_row_ix));
    }
    if sec.rows.len() >= MAX_GEOM_ROWS {
        return Err(PathEditError::TooManyRows);
    }

    let use_rel = matches!(
        sec.rows[after_row_ix],
        GeomRow::RelMoveTo { .. }
            | GeomRow::RelLineTo { .. }
            | GeomRow::RelCubBezTo { .. }
            | GeomRow::RelQuadBezTo { .. }
    );
    let new_row = if use_rel {
        if !w.is_finite() || !h.is_finite() || w.abs() < 1e-12 || h.abs() < 1e-12 {
            return Err(PathEditError::SingularTransform);
        }
        GeomRow::RelLineTo { x: lx / w, y: ly / h }
    } else {
        GeomRow::LineTo { x: lx, y: ly }
    };

    // On a closed subpath, inserting with `after_row_ix` pointing at the closing seam row
    // splits the closing edge (inserting just before the closing row) so the polygon stays closed.
    let (sub_start, sub_end) = subpath_bounds(&sec.rows, after_row_ix);
    let is_closed = is_subpath_closed(&sec.rows[sub_start..sub_end], w, h);
    let insert_at = if is_closed && after_row_ix == sub_end - 1 {
        sub_end - 1
    } else {
        after_row_ix + 1
    };

    sec.rows.insert(insert_at, new_row);

    Ok(vec![DiagramOp::SetShape {
        page_id: page.id,
        shape: Box::new(updated),
    }])
}

/// Deletes the vertex at `row_ix` in geometry section `sec_ix` of `shape_id`,
/// keeping subpaths well-formed and closed subpaths closed, returning an atomic
/// undoable `Vec<DiagramOp>`.
pub fn delete_vertex_ops(
    doc: &Diagram,
    page_idx: usize,
    shape_id: ShapeId,
    sec_ix: u32,
    row_ix: usize,
) -> Result<Vec<DiagramOp>, PathEditError> {
    let page = doc.pages.get(page_idx).ok_or(PathEditError::InvalidPage)?;
    let orig = page
        .shape(shape_id)
        .ok_or(PathEditError::ShapeNotFound(shape_id))?;

    let mut updated = orig.clone();
    ensure_local_geoms(doc, &mut updated);
    let w = updated.xform.width;
    let h = updated.xform.height;

    let sec = updated
        .geoms
        .iter_mut()
        .find(|g| g.ix == sec_ix && !g.del)
        .ok_or(PathEditError::SectionNotFound(sec_ix))?;
    if row_ix >= sec.rows.len() {
        return Err(PathEditError::RowOutOfBounds(row_ix));
    }

    let (sub_start, sub_end) = subpath_bounds(&sec.rows, row_ix);
    let sub_len = sub_end - sub_start;
    let is_closed = is_subpath_closed(&sec.rows[sub_start..sub_end], w, h);

    // Closed subpath needs >= 4 vertices (5 rows: M + 3 edges + close) to delete one and leave >= 3.
    // Open subpath needs >= 3 rows to delete one and leave a segment (>= 2 rows).
    let min_rows_to_delete = if is_closed { 5 } else { 3 };
    if sub_len < min_rows_to_delete {
        return Err(PathEditError::CannotDeleteVertex);
    }

    let deleting_seam = row_ix == sub_start || (is_closed && row_ix == sub_end - 1);
    if deleting_seam {
        // Promote `sub_start + 1` to the new opening MoveTo/RelMoveTo, remove `sub_start`,
        // and re-close the final row if closed.
        let new_start_local = row_endpoint_local(&sec.rows[sub_start + 1], w, h)
            .ok_or(PathEditError::UnsupportedRow)?;
        let was_rel = matches!(sec.rows[sub_start], GeomRow::RelMoveTo { .. });
        let promoted = if was_rel {
            if !w.is_finite() || !h.is_finite() || w.abs() < 1e-12 || h.abs() < 1e-12 {
                return Err(PathEditError::SingularTransform);
            }
            GeomRow::RelMoveTo {
                x: new_start_local.0 / w,
                y: new_start_local.1 / h,
            }
        } else {
            GeomRow::MoveTo {
                x: new_start_local.0,
                y: new_start_local.1,
            }
        };
        sec.rows[sub_start + 1] = promoted;
        sec.rows.remove(sub_start);
        if is_closed {
            let new_close_ix = sub_end - 2;
            apply_handle_move(
                &mut sec.rows[new_close_ix],
                HandleKind::Anchor,
                new_start_local.0,
                new_start_local.1,
                w,
                h,
            )?;
        }
    } else {
        sec.rows.remove(row_ix);
    }

    Ok(vec![DiagramOp::SetShape {
        page_id: page.id,
        shape: Box::new(updated),
    }])
}

// ── Internal vertex-editing helpers ──────────────────────────────────────────

fn ensure_local_geoms(doc: &Diagram, shape: &mut Shape) {
    if shape.geoms.is_empty() && shape.master_id.is_some() {
        shape.geoms = resolve_geoms(doc, shape, shape.master_id);
    }
}

fn apply_handle_move(
    row: &mut GeomRow,
    handle: HandleKind,
    lx: f64,
    ly: f64,
    w: f64,
    h: f64,
) -> Result<(), PathEditError> {
    let rel = || -> Result<(f64, f64), PathEditError> {
        if !w.is_finite() || !h.is_finite() || w.abs() < 1e-12 || h.abs() < 1e-12 {
            return Err(PathEditError::SingularTransform);
        }
        Ok((lx / w, ly / h))
    };
    match (row, handle) {
        (GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y }, HandleKind::Anchor) => {
            *x = lx;
            *y = ly;
            Ok(())
        }
        (GeomRow::RelMoveTo { x, y } | GeomRow::RelLineTo { x, y }, HandleKind::Anchor) => {
            let (rx, ry) = rel()?;
            *x = rx;
            *y = ry;
            Ok(())
        }
        (GeomRow::RelCubBezTo { x, y, .. }, HandleKind::Anchor) => {
            let (rx, ry) = rel()?;
            *x = rx;
            *y = ry;
            Ok(())
        }
        (GeomRow::RelCubBezTo { a, b, .. }, HandleKind::Ctrl1) => {
            let (rx, ry) = rel()?;
            *a = rx;
            *b = ry;
            Ok(())
        }
        (GeomRow::RelCubBezTo { c, d, .. }, HandleKind::Ctrl2) => {
            let (rx, ry) = rel()?;
            *c = rx;
            *d = ry;
            Ok(())
        }
        (GeomRow::RelQuadBezTo { x, y, .. }, HandleKind::Anchor) => {
            let (rx, ry) = rel()?;
            *x = rx;
            *y = ry;
            Ok(())
        }
        (GeomRow::RelQuadBezTo { a, b, .. }, HandleKind::Ctrl1) => {
            let (rx, ry) = rel()?;
            *a = rx;
            *b = ry;
            Ok(())
        }
        _ => Err(PathEditError::UnsupportedRow),
    }
}

fn row_endpoint_local(row: &GeomRow, w: f64, h: f64) -> Option<(f64, f64)> {
    match *row {
        GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => Some((x, y)),
        GeomRow::RelMoveTo { x, y }
        | GeomRow::RelLineTo { x, y }
        | GeomRow::RelCubBezTo { x, y, .. }
        | GeomRow::RelQuadBezTo { x, y, .. } => Some((x * w, y * h)),
        _ => None,
    }
}

fn is_move_row(row: &GeomRow) -> bool {
    matches!(row, GeomRow::MoveTo { .. } | GeomRow::RelMoveTo { .. })
}

fn subpath_bounds(rows: &[GeomRow], row_ix: usize) -> (usize, usize) {
    let mut start = row_ix;
    while start > 0 && !is_move_row(&rows[start]) {
        start -= 1;
    }
    let mut end = row_ix + 1;
    while end < rows.len() && !is_move_row(&rows[end]) {
        end += 1;
    }
    (start, end)
}

fn is_subpath_closed(sub: &[GeomRow], w: f64, h: f64) -> bool {
    if sub.len() < 3 {
        return false;
    }
    let Some(p0) = row_endpoint_local(&sub[0], w, h) else {
        return false;
    };
    let Some(p1) = row_endpoint_local(&sub[sub.len() - 1], w, h) else {
        return false;
    };
    hypot(sub_pt(p0, p1)) <= CLOSE_TOL_IN
}

fn find_closed_seam_partner(rows: &[GeomRow], row_ix: usize, w: f64, h: f64) -> Option<usize> {
    let (start, end) = subpath_bounds(rows, row_ix);
    if !is_subpath_closed(&rows[start..end], w, h) {
        return None;
    }
    if row_ix == start {
        Some(end - 1)
    } else if row_ix == end - 1 {
        Some(start)
    } else {
        None
    }
}

// ── Vector math helpers ──────────────────────────────────────────────────────

#[inline]
fn add(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 + b.0, a.1 + b.1)
}

#[inline]
fn sub(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 - b.0, a.1 - b.1)
}

#[inline]
fn sub_pt(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 - b.0, a.1 - b.1)
}

#[inline]
fn scale(a: (f64, f64), s: f64) -> (f64, f64) {
    (a.0 * s, a.1 * s)
}

#[inline]
fn neg(a: (f64, f64)) -> (f64, f64) {
    (-a.0, -a.1)
}

#[inline]
fn dot(a: (f64, f64), b: (f64, f64)) -> f64 {
    a.0 * b.0 + a.1 * b.1
}

#[inline]
fn hypot(a: (f64, f64)) -> f64 {
    a.0.hypot(a.1)
}

#[inline]
fn normalize(a: (f64, f64)) -> (f64, f64) {
    let l = hypot(a);
    if l > 1e-12 {
        (a.0 / l, a.1 / l)
    } else {
        (0.0, 0.0)
    }
}

fn point_seg_dist_sq(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let l2 = dx * dx + dy * dy;
    if l2 < 1e-18 {
        let ex = p.0 - a.0;
        let ey = p.1 - a.1;
        return ex * ex + ey * ey;
    }
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / l2).clamp(0.0, 1.0);
    let qx = a.0 + t * dx;
    let qy = a.1 + t * dy;
    let ex = p.0 - qx;
    let ey = p.1 - qy;
    ex * ex + ey * ey
}
