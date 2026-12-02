//! Geometry lowering, 2D affine transforms, analytical hatch clipping, and
//! hit-testing (docs/spec/officina-diagram.md §4.3, §5.2, §6.2, §6.4).

use std::f64::consts::{FRAC_PI_2, PI, TAU};

use crate::model::*;
use crate::units::PT_PER_IN;

/// 2D affine matrix `[a, b, c, d, e, f]`: `x' = a*x + c*y + e`, `y' = b*x + d*y + f`.
pub type Affine2D = [f64; 6];

pub const IDENTITY: Affine2D = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// Cubic Bézier handle factor for a 90° circular arc.
const K_CIRCLE: f64 = 0.552_284_749_830_793_6;
/// Tolerance in inches for matching subpath start and end (Visio open-vs-closed rule).
pub const CLOSE_TOL_IN: f64 = 1e-5;

#[inline]
pub fn mul(m: &Affine2D, n: &Affine2D) -> Affine2D {
    [
        m[0] * n[0] + m[2] * n[1],
        m[1] * n[0] + m[3] * n[1],
        m[0] * n[2] + m[2] * n[3],
        m[1] * n[2] + m[3] * n[3],
        m[0] * n[4] + m[2] * n[5] + m[4],
        m[1] * n[4] + m[3] * n[5] + m[5],
    ]
}

#[inline]
pub fn apply(m: &Affine2D, x: f64, y: f64) -> (f64, f64) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

#[inline]
pub fn det(m: &Affine2D) -> f64 {
    m[0] * m[3] - m[1] * m[2]
}

pub fn invert(m: &Affine2D) -> Option<Affine2D> {
    let d = det(m);
    if !d.is_finite() || d.abs() < 1e-12 {
        return None;
    }
    let inv = 1.0 / d;
    let a = m[3] * inv;
    let b = -m[1] * inv;
    let c = -m[2] * inv;
    let d2 = m[0] * inv;
    let e = -(a * m[4] + c * m[5]);
    let f = -(b * m[4] + d2 * m[5]);
    Some([a, b, c, d2, e, f])
}

/// Exact `[MS-VSDX]` local → parent transform:
/// `T(PinX, PinY) · R(Angle) · S(FlipX ? -1 : 1, FlipY ? -1 : 1) · T(-LocPinX, -LocPinY)`.
pub fn shape_to_parent(x: &Xform2D) -> Affine2D {
    let (s, c) = x.angle.sin_cos();
    let fx = if x.flip_x { -1.0 } else { 1.0 };
    let fy = if x.flip_y { -1.0 } else { 1.0 };
    let rs = [c * fx, s * fx, -s * fy, c * fy, x.pin_x, x.pin_y];
    mul(&rs, &[1.0, 0.0, 0.0, 1.0, -x.loc_pin_x, -x.loc_pin_y])
}

/// Exact `[MS-VSDX]` text-block transform in parent coordinates:
/// `M_shape · T(TxtPinX, TxtPinY) · R(TxtAngle) · T(-TxtLocPinX, -TxtLocPinY)`.
pub fn text_to_parent(shape_xf: &Affine2D, t: &TextTransform) -> Affine2D {
    let (s, c) = t.angle.sin_cos();
    let local = mul(
        &[c, s, -s, c, t.pin_x, t.pin_y],
        &[1.0, 0.0, 0.0, 1.0, -t.loc_pin_x, -t.loc_pin_y],
    );
    mul(shape_xf, &local)
}

/// Un-mirrors the text box's local axes around its center `(w/2, h/2)` when a
/// composed shape/group transform has negative determinant (or inverted horizontal
/// axis from `FlipX`/`FlipY`), so glyphs never render backwards (§4.3).
pub fn unmirror_text_xform(m: Affine2D, w: f64, h: f64) -> Affine2D {
    if det(&m) >= 0.0 {
        return m;
    }
    // Flip local X about the text box center `w / 2` to restore right-handed glyph axes.
    let unflip = mul(
        &[1.0, 0.0, 0.0, 1.0, w * 0.5, h * 0.5],
        &mul(&[-1.0, 0.0, 0.0, 1.0, 0.0, 0.0], &[1.0, 0.0, 0.0, 1.0, -w * 0.5, -h * 0.5]),
    );
    mul(&m, &unflip)
}

/// Axis-aligned bounding box `[min_x, min_y, max_x, max_y]` of `(0..w, 0..h)` under `m`.
pub fn transformed_box_aabb(m: &Affine2D, w: f64, h: f64) -> [f64; 4] {
    let pts = [apply(m, 0.0, 0.0), apply(m, w, 0.0), apply(m, 0.0, h), apply(m, w, h)];
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    for (x, y) in pts {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    [x0, y0, x1, y1]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FillRule {
    #[default]
    NonZero,
    EvenOdd,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathStep {
    MoveTo(f64, f64),
    LineTo(f64, f64),
    CubicTo(f64, f64, f64, f64, f64, f64),
    Close,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VecPath {
    pub steps: Vec<PathStep>,
    pub filled: bool,
    pub stroked: bool,
    pub fill_rule: FillRule,
}

impl VecPath {
    pub fn transform(&self, m: &Affine2D) -> VecPath {
        let steps = self
            .steps
            .iter()
            .map(|&s| match s {
                PathStep::MoveTo(x, y) => {
                    let (nx, ny) = apply(m, x, y);
                    PathStep::MoveTo(nx, ny)
                }
                PathStep::LineTo(x, y) => {
                    let (nx, ny) = apply(m, x, y);
                    PathStep::LineTo(nx, ny)
                }
                PathStep::CubicTo(x1, y1, x2, y2, x, y) => {
                    let (a, b) = apply(m, x1, y1);
                    let (c, d) = apply(m, x2, y2);
                    let (e, f) = apply(m, x, y);
                    PathStep::CubicTo(a, b, c, d, e, f)
                }
                PathStep::Close => PathStep::Close,
            })
            .collect();
        VecPath { steps, filled: self.filled, stroked: self.stroked, fill_rule: self.fill_rule }
    }

    pub fn aabb(&self) -> Option<[f64; 4]> {
        let mut x0 = f64::INFINITY;
        let mut y0 = f64::INFINITY;
        let mut x1 = f64::NEG_INFINITY;
        let mut y1 = f64::NEG_INFINITY;
        let mut any = false;
        let mut add = |x: f64, y: f64| {
            if x.is_finite() && y.is_finite() {
                any = true;
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        };
        for &s in &self.steps {
            match s {
                PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) => add(x, y),
                PathStep::CubicTo(x1c, y1c, x2c, y2c, x, y) => {
                    add(x1c, y1c);
                    add(x2c, y2c);
                    add(x, y);
                }
                PathStep::Close => {}
            }
        }
        any.then_some([x0, y0, x1, y1])
    }
}

/// Lowers all visible geometry sections of `shape` into cubic Bézier paths in
/// shape-local Visio inches, enforcing `MAX_SHAPE_SEGMENTS`.
pub fn lower_shape_geoms(geoms: &[GeomSection], w: f64, h: f64) -> Vec<VecPath> {
    let mut out = Vec::new();
    let mut budget = MAX_SHAPE_SEGMENTS;
    for sec in geoms {
        if sec.del || sec.no_show {
            continue;
        }
        let mut lowered = lower_section(sec, w, h, &mut budget);
        out.append(&mut lowered);
        if budget == 0 {
            break;
        }
    }
    out
}

/// Extracts `InfiniteLine` construction guides `((x0, y0), (x1, y1))` in local coords.
pub fn infinite_lines(geoms: &[GeomSection]) -> Vec<((f64, f64), (f64, f64))> {
    let mut out = Vec::new();
    for sec in geoms {
        if sec.del || sec.no_show {
            continue;
        }
        for row in &sec.rows {
            if let GeomRow::InfiniteLine { x, y, a, b } = *row {
                if x.is_finite() && y.is_finite() && a.is_finite() && b.is_finite() && (a - x).hypot(b - y) > 1e-9 {
                    out.push(((x, y), (a, b)));
                }
            }
        }
    }
    out
}

/// Lowers one `[MS-VSDX]` `<Section N="Geometry">` into cubic Bézier [`VecPath`]s.
pub fn lower_section(sec: &GeomSection, w: f64, h: f64, shape_budget: &mut usize) -> Vec<VecPath> {
    if sec.del || sec.no_show || !w.is_finite() || !h.is_finite() {
        return Vec::new();
    }
    let mut steps: Vec<PathStep> = Vec::new();
    let mut extra_paths: Vec<VecPath> = Vec::new();
    let mut pen = (0.0f64, 0.0f64);
    let mut sub_start: Option<(f64, f64)> = None;
    let mut sub_count = 0usize;
    let mut any_closed = false;

    let close_if_matched = |steps: &mut Vec<PathStep>, start: Option<(f64, f64)>, cur: (f64, f64), any_closed: &mut bool| {
        if let Some((sx, sy)) = start {
            if (cur.0 - sx).hypot(cur.1 - sy) <= CLOSE_TOL_IN && !matches!(steps.last(), Some(PathStep::MoveTo(_, _) | PathStep::Close)) {
                steps.push(PathStep::Close);
                *any_closed = true;
            }
        }
    };

    let mut idx = 0usize;
    while idx < sec.rows.len() && *shape_budget > 0 {
        match &sec.rows[idx] {
            GeomRow::MoveTo { x, y } if x.is_finite() && y.is_finite() => {
                close_if_matched(&mut steps, sub_start, pen, &mut any_closed);
                steps.push(PathStep::MoveTo(*x, *y));
                pen = (*x, *y);
                sub_start = Some(pen);
                sub_count += 1;
                *shape_budget = shape_budget.saturating_sub(1);
            }
            GeomRow::RelMoveTo { x, y } if x.is_finite() && y.is_finite() => {
                close_if_matched(&mut steps, sub_start, pen, &mut any_closed);
                let p = (x * w, y * h);
                steps.push(PathStep::MoveTo(p.0, p.1));
                pen = p;
                sub_start = Some(pen);
                sub_count += 1;
                *shape_budget = shape_budget.saturating_sub(1);
            }
            GeomRow::LineTo { x, y } if x.is_finite() && y.is_finite() => {
                if sub_start.is_none() {
                    steps.push(PathStep::MoveTo(pen.0, pen.1));
                    sub_start = Some(pen);
                    sub_count += 1;
                }
                steps.push(PathStep::LineTo(*x, *y));
                pen = (*x, *y);
                *shape_budget = shape_budget.saturating_sub(1);
            }
            GeomRow::RelLineTo { x, y } if x.is_finite() && y.is_finite() => {
                if sub_start.is_none() {
                    steps.push(PathStep::MoveTo(pen.0, pen.1));
                    sub_start = Some(pen);
                    sub_count += 1;
                }
                let p = (x * w, y * h);
                steps.push(PathStep::LineTo(p.0, p.1));
                pen = p;
                *shape_budget = shape_budget.saturating_sub(1);
            }
            GeomRow::ArcTo { x, y, a } if x.is_finite() && y.is_finite() && a.is_finite() => {
                if sub_start.is_none() {
                    steps.push(PathStep::MoveTo(pen.0, pen.1));
                    sub_start = Some(pen);
                    sub_count += 1;
                }
                emit_arc_to(&mut steps, pen, (*x, *y), *a, shape_budget);
                pen = (*x, *y);
            }
            GeomRow::EllipticalArcTo { x, y, a, b, c, d }
                if x.is_finite() && y.is_finite() && a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite() =>
            {
                if sub_start.is_none() {
                    steps.push(PathStep::MoveTo(pen.0, pen.1));
                    sub_start = Some(pen);
                    sub_count += 1;
                }
                emit_elliptical_arc_to(&mut steps, pen, (*x, *y), (*a, *b), *c, *d, shape_budget);
                pen = (*x, *y);
            }
            GeomRow::RelEllipticalArcTo { x, y, a, b, c, d }
                if x.is_finite() && y.is_finite() && a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite() =>
            {
                // Scale ONLY (x, y, a, b) by (w, h); angle c and aspect ratio d are unscaled.
                if sub_start.is_none() {
                    steps.push(PathStep::MoveTo(pen.0, pen.1));
                    sub_start = Some(pen);
                    sub_count += 1;
                }
                let end = (x * w, y * h);
                emit_elliptical_arc_to(&mut steps, pen, end, (a * w, b * h), *c, *d, shape_budget);
                pen = end;
            }
            GeomRow::Ellipse { x, y, a, b, c, d }
                if x.is_finite() && y.is_finite() && a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite() =>
            {
                // Standalone closed ellipse: center (x,y), major point (a,b), minor point (c,d).
                close_if_matched(&mut steps, sub_start, pen, &mut any_closed);
                emit_ellipse(&mut steps, (*x, *y), (*a, *b), (*c, *d), shape_budget);
                sub_start = None;
                sub_count += 1;
                any_closed = true;
                pen = (*a, *b);
            }
            GeomRow::RelCubBezTo { x, y, a, b, c, d }
                if x.is_finite() && y.is_finite() && a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite() =>
            {
                if sub_start.is_none() {
                    steps.push(PathStep::MoveTo(pen.0, pen.1));
                    sub_start = Some(pen);
                    sub_count += 1;
                }
                let end = (x * w, y * h);
                steps.push(PathStep::CubicTo(a * w, b * h, c * w, d * h, end.0, end.1));
                pen = end;
                *shape_budget = shape_budget.saturating_sub(1);
            }
            GeomRow::RelQuadBezTo { x, y, a, b } if x.is_finite() && y.is_finite() && a.is_finite() && b.is_finite() => {
                if sub_start.is_none() {
                    steps.push(PathStep::MoveTo(pen.0, pen.1));
                    sub_start = Some(pen);
                    sub_count += 1;
                }
                let (qx, qy) = (a * w, b * h);
                let (ex, ey) = (x * w, y * h);
                let c1 = (pen.0 + (2.0 / 3.0) * (qx - pen.0), pen.1 + (2.0 / 3.0) * (qy - pen.1));
                let c2 = (ex + (2.0 / 3.0) * (qx - ex), ey + (2.0 / 3.0) * (qy - ey));
                steps.push(PathStep::CubicTo(c1.0, c1.1, c2.0, c2.1, ex, ey));
                pen = (ex, ey);
                *shape_budget = shape_budget.saturating_sub(1);
            }
            GeomRow::PolylineTo { x, y, x_rel, y_rel, pts } if x.is_finite() && y.is_finite() => {
                if sub_start.is_none() {
                    steps.push(PathStep::MoveTo(pen.0, pen.1));
                    sub_start = Some(pen);
                    sub_count += 1;
                }
                let sx = if *x_rel { w } else { 1.0 };
                let sy = if *y_rel { h } else { 1.0 };
                for &(px, py) in pts.iter().take(MAX_CTRL_PTS) {
                    if *shape_budget == 0 {
                        break;
                    }
                    if px.is_finite() && py.is_finite() {
                        let p = (px * sx, py * sy);
                        steps.push(PathStep::LineTo(p.0, p.1));
                        pen = p;
                        *shape_budget = shape_budget.saturating_sub(1);
                    }
                }
                if *shape_budget > 0 && (pen.0 - *x).hypot(pen.1 - *y) > 1e-9 {
                    steps.push(PathStep::LineTo(*x, *y));
                    pen = (*x, *y);
                    *shape_budget = shape_budget.saturating_sub(1);
                }
            }
            GeomRow::NurbsTo { x, y, a, b, c, d, degree, x_rel, y_rel, pts }
                if x.is_finite() && y.is_finite() && a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite() =>
            {
                if sub_start.is_none() {
                    steps.push(PathStep::MoveTo(pen.0, pen.1));
                    sub_start = Some(pen);
                    sub_count += 1;
                }
                emit_nurbs_to(&mut steps, pen, (*x, *y), *a, *b, *c, *d, *degree, *x_rel, *y_rel, w, h, pts, shape_budget);
                pen = (*x, *y);
            }
            GeomRow::SplineStart { x, y, a, b, c, d }
                if x.is_finite() && y.is_finite() && a.is_finite() && b.is_finite() && c.is_finite() =>
            {
                if sub_start.is_none() {
                    steps.push(PathStep::MoveTo(pen.0, pen.1));
                    sub_start = Some(pen);
                    sub_count += 1;
                }
                let mut knots = vec![(*x, *y, *a)];
                let deg = *d;
                let (k_prev, k_first) = (*b, *c);
                while let Some(GeomRow::SplineKnot { x: kx, y: ky, a: ka }) = sec.rows.get(idx + 1) {
                    idx += 1;
                    if knots.len() < MAX_CTRL_PTS && kx.is_finite() && ky.is_finite() && ka.is_finite() {
                        knots.push((*kx, *ky, *ka));
                    }
                }
                let end = emit_spline(&mut steps, pen, k_prev, k_first, deg, &knots, shape_budget);
                pen = end;
            }
            GeomRow::SplineKnot { .. } => {
                // Orphan SplineKnot without preceding SplineStart: safely ignored (§5.2).
            }
            GeomRow::InfiniteLine { .. } => {
                // Construction guide: extracted via `infinite_lines()`, omitted from shape outline.
            }
            GeomRow::Preset { name, adj } => {
                let adj_arc: Vec<(std::sync::Arc<str>, i64)> = adj.iter().map(|(k, v)| (std::sync::Arc::from(k.as_str()), *v)).collect();
                let g = officina_shapes::Geom::Preset { name: std::sync::Arc::from(name.as_str()), adj: adj_arc };
                // Evaluate in EMU-scale integer box for crisp precision, clamped to avoid i64 overflow.
                let bw = (w.abs() * 100_000.0).round().clamp(1.0, 100_000_000.0) as i64;
                let bh = (h.abs() * 100_000.0).round().clamp(1.0, 100_000_000.0) as i64;
                let (paths, _) = officina_shapes::geom::paths(&g, bw, bh);
                for p in paths {
                    let sx = if p.w > 0 { w / p.w as f64 } else { 1.0 };
                    let sy = if p.h > 0 { h / p.h as f64 } else { 1.0 };
                    let map = |ix: i64, iy: i64| (ix as f64 * sx, h - iy as f64 * sy);
                    let mut psteps = Vec::with_capacity(p.cmds.len());
                    for cmd in p.cmds {
                        if *shape_budget == 0 {
                            break;
                        }
                        *shape_budget = shape_budget.saturating_sub(1);
                        psteps.push(match cmd {
                            officina_shapes::PathCmd::Move(ix, iy) => {
                                let (px, py) = map(ix, iy);
                                PathStep::MoveTo(px, py)
                            }
                            officina_shapes::PathCmd::Line(ix, iy) => {
                                let (px, py) = map(ix, iy);
                                PathStep::LineTo(px, py)
                            }
                            officina_shapes::PathCmd::Cubic(a, b, c, d, e, f) => {
                                let (x1, y1) = map(a, b);
                                let (x2, y2) = map(c, d);
                                let (x3, y3) = map(e, f);
                                PathStep::CubicTo(x1, y1, x2, y2, x3, y3)
                            }
                            officina_shapes::PathCmd::Close => PathStep::Close,
                        });
                    }
                    if !psteps.is_empty() {
                        extra_paths.push(VecPath {
                            steps: psteps,
                            filled: !sec.no_fill && p.filled,
                            stroked: !sec.no_line && p.stroked,
                            fill_rule: FillRule::NonZero,
                        });
                    }
                }
            }
            _ => {}
        }
        idx += 1;
    }
    close_if_matched(&mut steps, sub_start, pen, &mut any_closed);

    if !steps.is_empty() {
        let filled = !sec.no_fill && any_closed;
        let stroked = !sec.no_line;
        let fill_rule = if sub_count > 1 { FillRule::EvenOdd } else { FillRule::NonZero };
        extra_paths.insert(0, VecPath { steps, filled, stroked, fill_rule });
    }
    extra_paths
}

fn emit_arc_to(steps: &mut Vec<PathStep>, p0: (f64, f64), p1: (f64, f64), bow: f64, budget: &mut usize) {
    let dx = p1.0 - p0.0;
    let dy = p1.1 - p0.1;
    let chord = dx.hypot(dy);
    if chord < 1e-9 || *budget == 0 {
        return;
    }
    if bow.abs() < 1e-9 {
        steps.push(PathStep::LineTo(p1.0, p1.1));
        *budget = budget.saturating_sub(1);
        return;
    }
    let half = chord * 0.5;
    let r = (half * half + bow * bow) / (2.0 * bow.abs());
    let d_center = r - bow.abs();
    // Unit perpendicular to chord: bow > 0 bows to the left of p0->p1 in Visio Y-up coords.
    let nx = -dy / chord;
    let ny = dx / chord;
    let sign = if bow > 0.0 { -1.0 } else { 1.0 };
    let mx = (p0.0 + p1.0) * 0.5;
    let my = (p0.1 + p1.1) * 0.5;
    let cx = mx + nx * d_center * sign;
    let cy = my + ny * d_center * sign;
    let a0 = (p0.1 - cy).atan2(p0.0 - cx);
    let a1 = (p1.1 - cy).atan2(p1.0 - cx);
    let mut sweep = a1 - a0;
    // bow > 0 curves left of chord → clockwise (negative sweep); bow < 0 → CCW (positive sweep).
    if bow > 0.0 {
        if sweep >= 0.0 {
            sweep -= TAU;
        }
    } else if sweep <= 0.0 {
        sweep += TAU;
    }
    emit_circular_arc_cubics(steps, cx, cy, r, a0, sweep, budget);
}

fn emit_circular_arc_cubics(steps: &mut Vec<PathStep>, cx: f64, cy: f64, r: f64, a0: f64, sweep: f64, budget: &mut usize) {
    let n = ((sweep.abs() / FRAC_PI_2).ceil() as usize).clamp(1, 4);
    let step = sweep / n as f64;
    let alpha = (4.0 / 3.0) * (step * 0.25).tan();
    let mut cur = a0;
    for _ in 0..n {
        if *budget == 0 {
            break;
        }
        let next = cur + step;
        let (s0, c0) = cur.sin_cos();
        let (s1, c1) = next.sin_cos();
        let x0 = cx + r * c0;
        let y0 = cy + r * s0;
        let x3 = cx + r * c1;
        let y3 = cy + r * s1;
        let x1 = x0 - alpha * r * s0;
        let y1 = y0 + alpha * r * c0;
        let x2 = x3 + alpha * r * s1;
        let y2 = y3 - alpha * r * c1;
        steps.push(PathStep::CubicTo(x1, y1, x2, y2, x3, y3));
        *budget = budget.saturating_sub(1);
        cur = next;
    }
}

fn emit_elliptical_arc_to(
    steps: &mut Vec<PathStep>,
    p0: (f64, f64),
    p1: (f64, f64),
    pm: (f64, f64),
    angle: f64,
    ratio: f64,
    budget: &mut usize,
) {
    if *budget == 0 {
        return;
    }
    let fallback = |steps: &mut Vec<PathStep>, budget: &mut usize| {
        if (p1.0 - p0.0).hypot(p1.1 - p0.1) >= 1e-9 && *budget > 0 {
            steps.push(PathStep::LineTo(p1.0, p1.1));
            *budget = budget.saturating_sub(1);
        }
    };
    if ratio <= 1e-9 || !ratio.is_finite() || (p1.0 - p0.0).hypot(p1.1 - p0.1) < 1e-9 {
        fallback(steps, budget);
        return;
    }
    // Transform into un-rotated frame where major axis is along X and Y is scaled by `ratio` -> circle!
    let (sa, ca) = angle.sin_cos();
    let to_circle = |p: (f64, f64)| -> (f64, f64) {
        let rx = p.0 * ca + p.1 * sa;
        let ry = (-p.0 * sa + p.1 * ca) * ratio;
        (rx, ry)
    };
    let from_circle = |p: (f64, f64)| -> (f64, f64) {
        let rx = p.0;
        let ry = p.1 / ratio;
        (rx * ca - ry * sa, rx * sa + ry * ca)
    };
    let c0 = to_circle(p0);
    let c1 = to_circle(p1);
    let cm = to_circle(pm);
    // Circumcircle of (c0, cm, c1).
    let d = 2.0 * (c0.0 * (cm.1 - c1.1) + cm.0 * (c1.1 - c0.1) + c1.0 * (c0.1 - cm.1));
    if d.abs() < 1e-9 || !d.is_finite() {
        fallback(steps, budget);
        return;
    }
    let s0 = c0.0 * c0.0 + c0.1 * c0.1;
    let sm = cm.0 * cm.0 + cm.1 * cm.1;
    let s1 = c1.0 * c1.0 + c1.1 * c1.1;
    let cx = (s0 * (cm.1 - c1.1) + sm * (c1.1 - c0.1) + s1 * (c0.1 - cm.1)) / d;
    let cy = (s0 * (c1.0 - cm.0) + sm * (c0.0 - c1.0) + s1 * (cm.0 - c0.0)) / d;
    let r = (c0.0 - cx).hypot(c0.1 - cy);
    if !r.is_finite() || r < 1e-9 {
        fallback(steps, budget);
        return;
    }
    let a0 = (c0.1 - cy).atan2(c0.0 - cx);
    let am = (cm.1 - cy).atan2(cm.0 - cx);
    let a1 = (c1.1 - cy).atan2(c1.0 - cx);
    let norm = |a: f64| a.rem_euclid(TAU);
    let ccw_m = norm(am - a0);
    let ccw_1 = norm(a1 - a0);
    let sweep = if ccw_m < ccw_1 { ccw_1 } else { ccw_1 - TAU };
    let mut circle_steps = Vec::new();
    let mut tmp_budget = (*budget).min(4);
    emit_circular_arc_cubics(&mut circle_steps, cx, cy, r, a0, sweep, &mut tmp_budget);
    for st in circle_steps {
        if let PathStep::CubicTo(x1, y1, x2, y2, x3, y3) = st {
            let q1 = from_circle((x1, y1));
            let q2 = from_circle((x2, y2));
            let q3 = from_circle((x3, y3));
            steps.push(PathStep::CubicTo(q1.0, q1.1, q2.0, q2.1, q3.0, q3.1));
            *budget = budget.saturating_sub(1);
        }
    }
}

fn emit_ellipse(steps: &mut Vec<PathStep>, center: (f64, f64), major: (f64, f64), minor: (f64, f64), budget: &mut usize) {
    if *budget < 5 {
        return;
    }
    let u = (major.0 - center.0, major.1 - center.1);
    let v = (minor.0 - center.0, minor.1 - center.1);
    let pt = |ux: f64, vy: f64| (center.0 + u.0 * ux + v.0 * vy, center.1 + u.1 * ux + v.1 * vy);
    let p0 = pt(1.0, 0.0);
    let p1 = pt(0.0, 1.0);
    let p2 = pt(-1.0, 0.0);
    let p3 = pt(0.0, -1.0);
    let k = K_CIRCLE;
    let c0a = pt(1.0, k);
    let c0b = pt(k, 1.0);
    let c1a = pt(-k, 1.0);
    let c1b = pt(-1.0, k);
    let c2a = pt(-1.0, -k);
    let c2b = pt(-k, -1.0);
    let c3a = pt(k, -1.0);
    let c3b = pt(1.0, -k);
    steps.push(PathStep::MoveTo(p0.0, p0.1));
    steps.push(PathStep::CubicTo(c0a.0, c0a.1, c0b.0, c0b.1, p1.0, p1.1));
    steps.push(PathStep::CubicTo(c1a.0, c1a.1, c1b.0, c1b.1, p2.0, p2.1));
    steps.push(PathStep::CubicTo(c2a.0, c2a.1, c2b.0, c2b.1, p3.0, p3.1));
    steps.push(PathStep::CubicTo(c3a.0, c3a.1, c3b.0, c3b.1, p0.0, p0.1));
    steps.push(PathStep::Close);
    *budget = budget.saturating_sub(5);
}

#[allow(clippy::too_many_arguments)]
fn emit_nurbs_to(
    steps: &mut Vec<PathStep>,
    start: (f64, f64),
    end: (f64, f64),
    knot_last: f64,
    weight_last: f64,
    knot_prev: f64,
    weight_prev: f64,
    degree: u8,
    x_rel: bool,
    y_rel: bool,
    w: f64,
    h: f64,
    pts: &[NurbsPoint],
    budget: &mut usize,
) {
    let fallback = |steps: &mut Vec<PathStep>, budget: &mut usize| {
        if *budget > 0 {
            steps.push(PathStep::LineTo(end.0, end.1));
            *budget = budget.saturating_sub(1);
        }
    };
    if !(1..=25).contains(&degree) || pts.len() > MAX_CTRL_PTS || weight_prev <= 0.0 || weight_last <= 0.0 {
        fallback(steps, budget);
        return;
    }
    let sx = if x_rel { w } else { 1.0 };
    let sy = if y_rel { h } else { 1.0 };
    // Full control polygon: implicit start, explicit pts, implicit end.
    let mut ctrl: Vec<(f64, f64, f64)> = Vec::with_capacity(pts.len() + 2);
    let mut raw_knots: Vec<f64> = Vec::with_capacity(pts.len() + 2);
    ctrl.push((start.0, start.1, weight_prev));
    raw_knots.push(knot_prev);
    for p in pts {
        if !p.x.is_finite() || !p.y.is_finite() || !p.knot.is_finite() || !p.weight.is_finite() || p.weight <= 0.0 {
            fallback(steps, budget);
            return;
        }
        ctrl.push((p.x * sx, p.y * sy, p.weight));
        raw_knots.push(p.knot);
    }
    ctrl.push((end.0, end.1, weight_last));
    raw_knots.push(knot_last);

    // Validate non-decreasing knots.
    if raw_knots.windows(2).any(|pair| pair[1] < pair[0]) {
        fallback(steps, budget);
        return;
    }
    let p_deg = (degree as usize).min(ctrl.len().saturating_sub(1));
    if p_deg == 0 {
        fallback(steps, budget);
        return;
    }
    // Build clamped B-spline knot vector of length `n + p + 1`.
    let n = ctrl.len();
    let total_knots = n + p_deg + 1;
    let k0 = raw_knots[0];
    let Some(&k1) = raw_knots.last() else {
        fallback(steps, budget);
        return;
    };
    if (k1 - k0).abs() < 1e-12 {
        fallback(steps, budget);
        return;
    }
    let mut kv = Vec::with_capacity(total_knots);
    for _ in 0..=p_deg {
        kv.push(k0);
    }
    let interior_needed = total_knots.saturating_sub(2 * (p_deg + 1));
    if interior_needed > 0 {
        if raw_knots.len() >= interior_needed + 2 {
            for &k in &raw_knots[1..=interior_needed] {
                kv.push(k.clamp(k0, k1));
            }
        } else {
            for i in 1..=interior_needed {
                let t = i as f64 / (interior_needed + 1) as f64;
                kv.push(k0 + (k1 - k0) * t);
            }
        }
    }
    for _ in 0..=p_deg {
        kv.push(k1);
    }

    let sample_count = (n * 8).clamp(8, MAX_CURVE_SEGMENTS.min(*budget).max(1));
    let mut prev = start;
    for i in 1..=sample_count {
        if *budget == 0 {
            break;
        }
        let t = if i == sample_count { k1 } else { k0 + (k1 - k0) * (i as f64 / sample_count as f64) };
        let pt = eval_nurbs(&ctrl, &kv, p_deg, t).unwrap_or(end);
        if (pt.0 - prev.0).hypot(pt.1 - prev.1) > 1e-7 || i == sample_count {
            steps.push(PathStep::LineTo(pt.0, pt.1));
            *budget = budget.saturating_sub(1);
            prev = pt;
        }
    }
}

fn eval_nurbs(ctrl: &[(f64, f64, f64)], kv: &[f64], deg: usize, t: f64) -> Option<(f64, f64)> {
    let n = ctrl.len();
    if kv.len() != n + deg + 1 {
        return None;
    }
    let t_max = kv[n];
    if (t - t_max).abs() < 1e-12 {
        let last = ctrl[n - 1];
        return Some((last.0, last.1));
    }
    // Find knot span `s` such that kv[s] <= t < kv[s+1].
    let mut s = deg;
    while s + 1 < n && t >= kv[s + 1] {
        s += 1;
    }
    // Rational de Boor in homogeneous coordinates `(w*x, w*y, w)`.
    let mut d: Vec<[f64; 3]> = (0..=deg)
        .map(|j| {
            let (x, y, w) = ctrl[s + j - deg];
            [x * w, y * w, w]
        })
        .collect();
    for r in 1..=deg {
        for j in (r..=deg).rev() {
            let i = s + j - deg;
            let denom = kv[i + deg + 1 - r] - kv[i];
            let alpha = if denom.abs() < 1e-12 { 0.0 } else { (t - kv[i]) / denom };
            for k in 0..3 {
                d[j][k] = (1.0 - alpha) * d[j - 1][k] + alpha * d[j][k];
            }
        }
    }
    let w = d[deg][2];
    if !w.is_finite() || w.abs() < 1e-12 {
        return None;
    }
    Some((d[deg][0] / w, d[deg][1] / w))
}

fn emit_spline(
    steps: &mut Vec<PathStep>,
    start: (f64, f64),
    k_prev: f64,
    _k_first: f64,
    degree: u8,
    knots: &[(f64, f64, f64)],
    budget: &mut usize,
) -> (f64, f64) {
    let Some(&(ex, ey, ek)) = knots.last() else { return start };
    if knots.len() == 1 || !(1..=25).contains(&degree) {
        if *budget > 0 {
            steps.push(PathStep::LineTo(ex, ey));
            *budget = budget.saturating_sub(1);
        }
        return (ex, ey);
    }
    let pts: Vec<NurbsPoint> = knots[..knots.len() - 1]
        .iter()
        .map(|&(x, y, k)| NurbsPoint { x, y, knot: k, weight: 1.0 })
        .collect();
    emit_nurbs_to(steps, start, (ex, ey), ek, 1.0, k_prev, 1.0, degree, false, false, 1.0, 1.0, &pts, budget);
    (ex, ey)
}

/// Flattens a closed [`VecPath`] into polygonal rings for analytical hatch clipping
/// and point-in-polygon hit-testing.
pub fn flatten_rings(path: &VecPath, tol: f64) -> Vec<Vec<(f64, f64)>> {
    let mut rings: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut cur: Vec<(f64, f64)> = Vec::new();
    let mut pen = (0.0, 0.0);
    for &step in &path.steps {
        match step {
            PathStep::MoveTo(x, y) => {
                if cur.len() >= 2 {
                    rings.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                cur.push((x, y));
                pen = (x, y);
            }
            PathStep::LineTo(x, y) => {
                cur.push((x, y));
                pen = (x, y);
            }
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                flatten_cubic(pen, (x1, y1), (x2, y2), (x3, y3), tol.max(1e-4), 0, &mut cur);
                pen = (x3, y3);
            }
            PathStep::Close => {
                if cur.len() >= 3 {
                    rings.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            }
        }
    }
    if cur.len() >= 2 {
        rings.push(cur);
    }
    rings
}

fn flatten_cubic(p0: (f64, f64), p1: (f64, f64), p2: (f64, f64), p3: (f64, f64), tol: f64, depth: u8, out: &mut Vec<(f64, f64)>) {
    let d1 = point_line_dist(p1, p0, p3);
    let d2 = point_line_dist(p2, p0, p3);
    if depth >= 8 || d1.max(d2) <= tol {
        out.push(p3);
        return;
    }
    let m01 = mid(p0, p1);
    let m12 = mid(p1, p2);
    let m23 = mid(p2, p3);
    let m012 = mid(m01, m12);
    let m123 = mid(m12, m23);
    let m = mid(m012, m123);
    flatten_cubic(p0, m01, m012, m, tol, depth + 1, out);
    flatten_cubic(m, m123, m23, p3, tol, depth + 1, out);
}

#[inline]
fn mid(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    ((a.0 + b.0) * 0.5, (a.1 + b.1) * 0.5)
}

fn point_line_dist(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len = dx.hypot(dy);
    if len < 1e-12 {
        return (p.0 - a.0).hypot(p.1 - a.1);
    }
    ((p.0 - a.0) * dy - (p.1 - a.1) * dx).abs() / len
}

/// Analytically clips vector hatch strokes to `path`'s filled interior in userspace
/// (0 Fresco isolation layers used, crisp at 800% zoom, clean vector PDF/SVG; §6.2 Rule 3).
pub fn clip_hatch_to_path(path: &VecPath, pattern: HatchPattern, spacing: f64, max_segments: usize) -> Vec<((f64, f64), (f64, f64))> {
    if !path.filled || !spacing.is_finite() || spacing <= 1e-6 || max_segments == 0 {
        return Vec::new();
    }
    let rings = flatten_rings(path, spacing * 0.05);
    if rings.is_empty() {
        return Vec::new();
    }
    let angles: &[f64] = match pattern {
        HatchPattern::Horizontal => &[0.0],
        HatchPattern::Vertical => &[FRAC_PI_2],
        HatchPattern::Diag45 => &[PI * 0.25],
        HatchPattern::Diag135 => &[PI * 0.75],
        HatchPattern::Cross => &[0.0, FRAC_PI_2],
        HatchPattern::CrossDiag => &[PI * 0.25, PI * 0.75],
    };
    let mut out = Vec::new();
    for &ang in angles {
        let (sa, ca) = ang.sin_cos();
        // Rotate rings by -ang so hatch lines are horizontal (constant y = v).
        let rot: Vec<Vec<(f64, f64)>> = rings
            .iter()
            .map(|r| r.iter().map(|&(x, y)| (x * ca + y * sa, -x * sa + y * ca)).collect())
            .collect();
        let mut vmin = f64::INFINITY;
        let mut vmax = f64::NEG_INFINITY;
        for r in &rot {
            for &(_, v) in r {
                vmin = vmin.min(v);
                vmax = vmax.max(v);
            }
        }
        let span = vmax - vmin;
        if !(vmin.is_finite() && vmax.is_finite() && span.is_finite()) || span < 1e-9 {
            continue;
        }
        let max_lines = 4_096usize;
        let raw_lines = (span / spacing).ceil();
        if !raw_lines.is_finite() || raw_lines <= 0.0 {
            continue;
        }
        let step = if raw_lines > max_lines as f64 {
            span / max_lines as f64
        } else {
            spacing
        };
        let n_lines = ((span / step).ceil() as usize).min(max_lines);
        for line_i in 0..=n_lines {
            if out.len() >= max_segments {
                break;
            }
            let v = vmin + (line_i as f64 + 0.5) * step;
            if !v.is_finite() || v > vmax {
                break;
            }
            let mut xs = Vec::new();
            for ring in &rot {
                let n = ring.len();
                if n < 3 {
                    continue;
                }
                for i in 0..n {
                    let (x0, y0) = ring[i];
                    let (x1, y1) = ring[(i + 1) % n];
                    if (y0 <= v && y1 > v) || (y1 <= v && y0 > v) {
                        let t = (v - y0) / (y1 - y0);
                        xs.push(x0 + t * (x1 - x0));
                    }
                }
            }
            xs.sort_by(|a, b| a.total_cmp(b));
            for pair in xs.chunks_exact(2) {
                if out.len() >= max_segments {
                    break;
                }
                let (u0, u1) = (pair[0], pair[1]);
                if u1 - u0 > 1e-7 {
                    let p0 = (u0 * ca - v * sa, u0 * sa + v * ca);
                    let p1 = (u1 * ca - v * sa, u1 * sa + v * ca);
                    out.push((p0, p1));
                }
            }
        }
    }
    out
}

/// Point-in-polygon check (even-odd or non-zero winding).
pub fn point_in_rings(rings: &[Vec<(f64, f64)>], px: f64, py: f64, rule: FillRule) -> bool {
    match rule {
        FillRule::EvenOdd => {
            let mut inside = false;
            for ring in rings {
                let n = ring.len();
                if n < 3 {
                    continue;
                }
                for i in 0..n {
                    let (x0, y0) = ring[i];
                    let (x1, y1) = ring[(i + 1) % n];
                    if (y0 > py) != (y1 > py) {
                        let x_int = x0 + (py - y0) * (x1 - x0) / (y1 - y0);
                        if px < x_int {
                            inside = !inside;
                        }
                    }
                }
            }
            inside
        }
        FillRule::NonZero => {
            let mut winding = 0i32;
            for ring in rings {
                let n = ring.len();
                if n < 3 {
                    continue;
                }
                for i in 0..n {
                    let (x0, y0) = ring[i];
                    let (x1, y1) = ring[(i + 1) % n];
                    let cross = (x1 - x0) * (py - y0) - (px - x0) * (y1 - y0);
                    if y0 <= py {
                        if y1 > py && cross > 0.0 {
                            winding += 1;
                        }
                    } else if y1 <= py && cross < 0.0 {
                        winding -= 1;
                    }
                }
            }
            winding != 0
        }
    }
}

/// Minimum distance from `(px, py)` to any segment of `rings`.
pub fn dist_to_rings(rings: &[Vec<(f64, f64)>], px: f64, py: f64, closed: bool) -> f64 {
    let mut best = f64::INFINITY;
    for ring in rings {
        let n = ring.len();
        if n < 2 {
            continue;
        }
        let segs = if closed { n } else { n - 1 };
        for i in 0..segs {
            let a = ring[i];
            let b = ring[(i + 1) % n];
            let dx = b.0 - a.0;
            let dy = b.1 - a.1;
            let l2 = dx * dx + dy * dy;
            let t = if l2 < 1e-18 { 0.0 } else { ((px - a.0) * dx + (py - a.1) * dy) / l2 }.clamp(0.0, 1.0);
            let qx = a.0 + t * dx;
            let qy = a.1 + t * dy;
            best = best.min((px - qx).hypot(py - qy));
        }
    }
    best
}

/// Hit-test result in page coordinates (`Visio` inches, bottom-left origin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitResult {
    pub shape_id: ShapeId,
    pub hit_stroke: bool,
}

pub use crate::spatial::{
    build_page_index, build_page_index_for_doc, hit_test_page_indexed, PageSpatialIndex,
};

/// Hit-tests foreground shapes on `page` in reverse z-order (§6.4):
/// skips hidden/locked layers and background pages, applies inverse composed
/// affines (skipping singular matrices), applies screen-space hit slop
/// `max(stroke_w / 2, 5 px / (zoom * 96))` for connectors/thin strokes, and
/// tests `NoFill` closed shapes on their stroked perimeter only.
pub fn hit_test_page(page: &Page, px: f64, py: f64, px_per_in: f64) -> Option<HitResult> {
    if page.is_background || !px.is_finite() || !py.is_finite() || !px_per_in.is_finite() || px_per_in <= 0.0 {
        return None;
    }
    let slop_in = 5.0 / px_per_in;
    for &sid in page.top_level.iter().rev() {
        if let Some(hit) = hit_test_shape(page, sid, &IDENTITY, &[], px, py, slop_in, 0) {
            return Some(hit);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn hit_test_shape(
    page: &Page,
    sid: ShapeId,
    parent_xf: &Affine2D,
    inherited_layers: &[LayerId],
    px: f64,
    py: f64,
    slop_in: f64,
    depth: usize,
) -> Option<HitResult> {
    if depth > MAX_GROUP_DEPTH {
        return None;
    }
    let s = page.shape(sid)?;
    let eff_layers = if s.layer_members.is_empty() { inherited_layers } else { &s.layer_members };
    let (visible, _, _, _, locked, _) = page.effective_layer_state(eff_layers);
    if !visible || locked {
        return None;
    }
    let m = mul(parent_xf, &shape_to_parent(&s.xform));
    if s.kind == ShapeKind::Group {
        for &cid in s.children.iter().rev() {
            if let Some(hit) = hit_test_shape(page, cid, &m, eff_layers, px, py, slop_in, depth + 1) {
                return Some(hit);
            }
        }
    }
    hit_test_shape_local(s, &m, px, py, slop_in)
}

/// Exact geometry/fill/stroke hit-test of a single shape `s` with composed page affine `m`.
/// Shared between brute-force [`hit_test_page`] and O(log N) [`hit_test_page_indexed`].
pub(crate) fn hit_test_shape_local(
    s: &Shape,
    m: &Affine2D,
    px: f64,
    py: f64,
    slop_in: f64,
) -> Option<HitResult> {
    let inv = invert(m)?;
    let (lx, ly) = apply(&inv, px, py);
    let paths = lower_shape_geoms(&s.geoms, s.xform.width, s.xform.height);
    if paths.is_empty() && matches!(s.kind, ShapeKind::Foreign { .. }) {
        if lx >= 0.0 && lx <= s.xform.width && ly >= 0.0 && ly <= s.xform.height {
            return Some(HitResult { shape_id: s.id, hit_stroke: false });
        }
        return None;
    }
    let stroke_half = s.style.stroke.as_ref().map_or(0.0, |st| (st.width_pt / PT_PER_IN) * 0.5);
    let tol = stroke_half.max(slop_in);
    let has_fill = !matches!(s.style.fill, Some(Fill::None) | None);
    for vp in &paths {
        let rings = flatten_rings(vp, 0.01);
        if vp.filled && has_fill && point_in_rings(&rings, lx, ly, vp.fill_rule) {
            return Some(HitResult { shape_id: s.id, hit_stroke: false });
        }
        if vp.stroked {
            let closed = vp.steps.iter().any(|st| matches!(st, PathStep::Close));
            if dist_to_rings(&rings, lx, ly, closed) <= tol {
                return Some(HitResult { shape_id: s.id, hit_stroke: true });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_and_unmirrored_text_transforms() {
        let xf = Xform2D {
            pin_x: 4.0,
            pin_y: 3.0,
            loc_pin_x: 1.0,
            loc_pin_y: 0.5,
            width: 2.0,
            height: 1.0,
            angle: FRAC_PI_2,
            flip_x: true,
            flip_y: false,
        };
        let m = shape_to_parent(&xf);
        // Pin maps to itself.
        let (px, py) = apply(&m, xf.loc_pin_x, xf.loc_pin_y);
        assert!((px - 4.0).abs() < 1e-9 && (py - 3.0).abs() < 1e-9);
        assert!(det(&m) < 0.0, "FlipX gives negative determinant");
        let tm = unmirror_text_xform(m, 2.0, 1.0);
        assert!(det(&tm) > 0.0, "unmirror_text_xform restores right-handed glyph axes");
        // Center of text box stays fixed under unmirror.
        let c0 = apply(&m, 1.0, 0.5);
        let c1 = apply(&tm, 1.0, 0.5);
        assert!((c0.0 - c1.0).abs() < 1e-9 && (c0.1 - c1.1).abs() < 1e-9);
    }

    #[test]
    fn lowers_all_visio_geometry_row_types_and_guards() {
        let sec = GeomSection {
            ix: 0,
            rows: vec![
                GeomRow::RelMoveTo { x: 0.0, y: 0.0 },
                GeomRow::RelLineTo { x: 1.0, y: 0.0 },
                GeomRow::ArcTo { x: 2.0, y: 1.0, a: 0.25 },
                GeomRow::EllipticalArcTo { x: 1.0, y: 2.0, a: 1.8, b: 1.8, c: 0.0, d: 1.5 },
                GeomRow::RelEllipticalArcTo { x: 0.0, y: 0.5, a: 0.2, b: 0.8, c: 0.0, d: 2.0 },
                GeomRow::RelCubBezTo { x: 0.0, y: 0.25, a: 0.1, b: 0.4, c: 0.05, d: 0.3 },
                GeomRow::RelQuadBezTo { x: 0.0, y: 0.0, a: 0.0, b: 0.1 },
            ],
            ..Default::default()
        };
        let mut budget = MAX_SHAPE_SEGMENTS;
        let vp = lower_section(&sec, 2.0, 2.0, &mut budget);
        assert_eq!(vp.len(), 1);
        assert!(vp[0].steps.len() >= 7);
        assert!(vp[0].steps.iter().any(|s| matches!(s, PathStep::CubicTo(..))));

        // Standalone Ellipse + NURBSTo + Spline + PolylineTo + Preset + InfiniteLine.
        let ell = GeomSection {
            ix: 1,
            rows: vec![GeomRow::Ellipse { x: 1.0, y: 1.0, a: 2.0, b: 1.0, c: 1.0, d: 1.5 }],
            ..Default::default()
        };
        let mut budget = MAX_SHAPE_SEGMENTS;
        let vp_ell = lower_section(&ell, 2.0, 2.0, &mut budget);
        assert_eq!(vp_ell.len(), 1);
        assert!(matches!(vp_ell[0].steps.last(), Some(PathStep::Close)));

        let nurbs = GeomSection {
            ix: 2,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::NurbsTo {
                    x: 2.0,
                    y: 0.0,
                    a: 1.0,
                    b: 1.0,
                    c: 0.0,
                    d: 1.0,
                    degree: 3,
                    x_rel: false,
                    y_rel: false,
                    pts: vec![
                        NurbsPoint { x: 0.5, y: 1.0, knot: 0.33, weight: 1.0 },
                        NurbsPoint { x: 1.5, y: 1.0, knot: 0.66, weight: 2.0 },
                    ],
                },
                // Degenerate degree-99 NURBS falls back cleanly to LineTo without panicking.
                GeomRow::NurbsTo {
                    x: 3.0,
                    y: 0.0,
                    a: 1.0,
                    b: 1.0,
                    c: 0.0,
                    d: 1.0,
                    degree: 99,
                    x_rel: false,
                    y_rel: false,
                    pts: vec![],
                },
            ],
            ..Default::default()
        };
        let mut budget = MAX_SHAPE_SEGMENTS;
        let vp_nurbs = lower_section(&nurbs, 3.0, 2.0, &mut budget);
        assert_eq!(vp_nurbs.len(), 1);
        assert!(vp_nurbs[0].steps.len() >= 10);

        let spline = GeomSection {
            ix: 3,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::SplineStart { x: 0.5, y: 1.0, a: 0.0, b: 0.0, c: 0.5, d: 2 },
                GeomRow::SplineKnot { x: 1.5, y: 1.0, a: 0.75 },
                GeomRow::SplineKnot { x: 2.0, y: 0.0, a: 1.0 },
                // Orphan SplineKnot outside active spline degrades safely to LineTo.
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::SplineKnot { x: 1.0, y: 0.0, a: 1.0 },
            ],
            ..Default::default()
        };
        let mut budget = MAX_SHAPE_SEGMENTS;
        let vp_spline = lower_section(&spline, 2.0, 2.0, &mut budget);
        assert_eq!(vp_spline.len(), 1);
        assert!(vp_spline[0].steps.len() >= 5);

        let poly = GeomSection {
            ix: 4,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::PolylineTo { x: 2.0, y: 0.0, x_rel: false, y_rel: false, pts: vec![(0.5, 0.5), (1.5, 0.5)] },
            ],
            ..Default::default()
        };
        let mut budget = MAX_SHAPE_SEGMENTS;
        let vp_poly = lower_section(&poly, 2.0, 2.0, &mut budget);
        assert_eq!(vp_poly.len(), 1);
        assert_eq!(vp_poly[0].steps.len(), 4);

        let preset = GeomSection {
            ix: 5,
            rows: vec![GeomRow::Preset { name: "roundRect".into(), adj: vec![("adj".into(), 20_000)] }],
            ..Default::default()
        };
        let mut budget = MAX_SHAPE_SEGMENTS;
        let vp_preset = lower_section(&preset, 2.0, 1.0, &mut budget);
        assert!(!vp_preset.is_empty() && !vp_preset[0].steps.is_empty());

        let guide = GeomSection {
            ix: 6,
            rows: vec![GeomRow::InfiniteLine { x: 1.0, y: 0.0, a: 1.0, b: 1.0 }],
            ..Default::default()
        };
        let mut budget = MAX_SHAPE_SEGMENTS;
        assert!(lower_section(&guide, 2.0, 2.0, &mut budget).is_empty());
        assert_eq!(infinite_lines(&[guide]).len(), 1);
    }

    #[test]
    fn analytical_hatch_clips_inside_box() {
        let sec = GeomSection::unit_rect();
        let mut budget = MAX_SHAPE_SEGMENTS;
        let vp = lower_section(&sec, 2.0, 1.0, &mut budget);
        let segs = clip_hatch_to_path(&vp[0], HatchPattern::Diag45, 0.25, 1024);
        assert!(!segs.is_empty());
        for ((x0, y0), (x1, y1)) in segs {
            assert!(x0 >= -1e-6 && x0 <= 2.0 + 1e-6);
            assert!(x1 >= -1e-6 && x1 <= 2.0 + 1e-6);
            assert!(y0 >= -1e-6 && y0 <= 1.0 + 1e-6);
            assert!(y1 >= -1e-6 && y1 <= 1.0 + 1e-6);
        }
    }

    #[test]
    fn hit_test_respects_z_order_nofill_and_layers() {
        let mut page = Page::new(1, "Page-1");
        page.layers.push(Layer { id: 0, name: "Hidden".into(), visible: false, ..Default::default() });
        let mut s1 = Shape::new_rect(1, 1.0, 1.0, 2.0, 2.0);
        s1.style.fill = Some(Fill::Solid(Color::rgb(0xFF, 0x00, 0x00)));
        let mut s2 = Shape::new_rect(2, 1.5, 1.5, 2.0, 2.0);
        s2.style.fill = Some(Fill::None);
        s2.style.stroke = Some(Stroke::default());
        let mut s3 = Shape::new_rect(3, 1.0, 1.0, 2.0, 2.0);
        s3.layer_members = vec![0];
        page.add_shape(s1);
        page.add_shape(s2);
        page.add_shape(s3);
        // s3 is hidden, s2 has NoFill, so interior of s1/s2 overlap hits s1.
        let hit = hit_test_page(&page, 2.0, 2.0, 96.0).unwrap();
        assert_eq!(hit.shape_id, 1);
        assert!(!hit.hit_stroke);
        // Perimeter of s2 at (3.5, 2.5) hits s2's stroke.
        let hit_edge = hit_test_page(&page, 3.5, 2.5, 96.0).unwrap();
        assert_eq!(hit_edge.shape_id, 2);
        assert!(hit_edge.hit_stroke);
    }
}
