//! Connector line-jump (bridge) resolution (`docs/spec/officina-diagram.md` §4.3, §5.4, D2).
//!
//! Uses a spatial sweep-line crossing detector across connector polylines,
//! respecting page `LineJumpCode` (`0..=5`), per-shape overrides, and
//! `LineJumpStyle` (`Arc`, `Gap`, `Square`, `Triangle`, `Sides2`), strictly
//! bounded to `MAX_JUMPS_PER_CONNECTOR = 64` and `MAX_JUMPS_PER_PAGE = 4_096`.

use crate::geom::PathStep;
use crate::model::{MAX_JUMPS_PER_CONNECTOR, MAX_JUMPS_PER_PAGE};

const K_CIRCLE: f64 = 0.552_284_749_830_793_6;

/// Hard ceiling on total connector segments processed by the sweep-line detector.
pub const MAX_SWEEP_SEGMENTS: usize = 16_384;
/// Hard ceiling on candidate segment-pair checks per sweep-line pass (guards against O(N^2) non-crossing DoS).
pub const MAX_SWEEP_PAIR_CHECKS: usize = 200_000;

/// Which crossing lines receive a jump (`PageLineJumpCode` / `LineJumpCode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum JumpCode {
    #[default]
    None = 0,
    Horizontal = 1,
    Vertical = 2,
    LastRouted = 3,
    /// Top z-order connector jumps over lower z-order connectors (`4`).
    DisplayOrder = 4,
    /// Bottom z-order connector jumps over higher z-order connectors (`5`).
    BottomDisplayOrder = 5,
}

impl JumpCode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Horizontal,
            2 => Self::Vertical,
            3 => Self::LastRouted,
            4 => Self::DisplayOrder,
            5 => Self::BottomDisplayOrder,
            _ => Self::None,
        }
    }
}

/// Visual shape of a line jump (`PageLineJumpStyle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum JumpStyle {
    #[default]
    Arc = 0,
    Gap = 1,
    Square = 2,
    Triangle = 3,
    Sides2 = 4,
}

impl JumpStyle {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Gap,
            2 => Self::Square,
            3 => Self::Triangle,
            4 => Self::Sides2,
            _ => Self::Arc,
        }
    }
}

/// Line-jump generation parameters derived from page routing properties.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JumpOptions {
    pub code: JumpCode,
    pub style: JumpStyle,
    /// Bridge half-width in inches.
    pub radius_in: f64,
}

impl Default for JumpOptions {
    fn default() -> Self {
        JumpOptions { code: JumpCode::None, style: JumpStyle::Arc, radius_in: 0.06 }
    }
}

/// Per-connector override metadata for line-jump resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectorJumpMeta {
    /// Per-shape `LineJumpCode` override (`None` = inherit page default; `Some(0)` = never jump).
    pub code_override: Option<u8>,
    /// Routing recency order (higher = routed more recently) for `JumpCode::LastRouted`.
    pub route_order: usize,
    /// Whether this connector is allowed to receive jumps.
    pub allow_jump: bool,
    /// Whether other connectors are allowed to jump over this connector.
    pub allow_be_jumped: bool,
}

impl Default for ConnectorJumpMeta {
    fn default() -> Self {
        ConnectorJumpMeta {
            code_override: None,
            route_order: 0,
            allow_jump: true,
            allow_be_jumped: true,
        }
    }
}

/// A single jump crossing along connector `connector_idx`, segment `seg_idx`, at parameter `t ∈ (0, 1)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineJump {
    pub connector_idx: usize,
    pub seg_idx: usize,
    pub t: f64,
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy)]
struct SweepSeg {
    conn_idx: usize,
    seg_idx: usize,
    p0: (f64, f64),
    p1: (f64, f64),
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
}

/// Finds bounded line-jump crossings across connector polylines (ordered back-to-front)
/// using a spatial sweep-line detector. Respects `MAX_JUMPS_PER_CONNECTOR` and
/// `MAX_JUMPS_PER_PAGE`.
pub fn find_line_jumps(polylines: &[&[(f64, f64)]], opts: &JumpOptions) -> Vec<LineJump> {
    if opts.code == JumpCode::None || polylines.len() < 2 {
        return Vec::new();
    }
    let meta: Vec<ConnectorJumpMeta> = (0..polylines.len())
        .map(|i| ConnectorJumpMeta { route_order: i, ..Default::default() })
        .collect();
    find_line_jumps_with_meta(polylines, &meta, opts)
}

/// Sweep-line crossing detector supporting per-connector `LineJumpCode` overrides
/// and `LastRouted` ordering. Strictly bounded to `MAX_JUMPS_PER_CONNECTOR` and
/// `MAX_JUMPS_PER_PAGE`; extra crossings skip bridges cleanly.
pub fn find_line_jumps_with_meta(
    polylines: &[&[(f64, f64)]],
    meta: &[ConnectorJumpMeta],
    opts: &JumpOptions,
) -> Vec<LineJump> {
    if polylines.len() < 2 {
        return Vec::new();
    }
    let any_override_active = meta.iter().any(|m| matches!(m.code_override, Some(1..=5)));
    if opts.code == JumpCode::None && !any_override_active {
        return Vec::new();
    }

    // Build flat segment list for X-axis sweep-line (capped at MAX_SWEEP_SEGMENTS).
    let mut segs: Vec<SweepSeg> = Vec::new();
    'collect: for (ci, poly) in polylines.iter().enumerate() {
        for (si, w) in poly.windows(2).enumerate() {
            if segs.len() >= MAX_SWEEP_SEGMENTS {
                break 'collect;
            }
            let (p0, p1) = (w[0], w[1]);
            if !p0.0.is_finite() || !p0.1.is_finite() || !p1.0.is_finite() || !p1.1.is_finite() {
                continue;
            }
            if (p1.0 - p0.0).hypot(p1.1 - p0.1) < 1e-6 {
                continue;
            }
            segs.push(SweepSeg {
                conn_idx: ci,
                seg_idx: si,
                p0,
                p1,
                min_x: p0.0.min(p1.0),
                max_x: p0.0.max(p1.0),
                min_y: p0.1.min(p1.1),
                max_y: p0.1.max(p1.1),
            });
        }
    }
    if segs.len() < 2 {
        return Vec::new();
    }

    segs.sort_by(|a, b| {
        a.min_x
            .total_cmp(&b.min_x)
            .then_with(|| a.min_y.total_cmp(&b.min_y))
            .then_with(|| a.conn_idx.cmp(&b.conn_idx))
            .then_with(|| a.seg_idx.cmp(&b.seg_idx))
    });

    let mut out = Vec::new();
    let mut per_conn = vec![0usize; polylines.len()];
    let mut active: Vec<usize> = Vec::new();
    let mut pair_checks = 0usize;
    let eps = 1e-6;

    'sweep: for cur_idx in 0..segs.len() {
        if out.len() >= MAX_JUMPS_PER_PAGE || pair_checks >= MAX_SWEEP_PAIR_CHECKS {
            break;
        }
        let s = segs[cur_idx];

        // Evict segments whose X interval ended before `s.min_x`.
        active.retain(|&ai| segs[ai].max_x >= s.min_x - eps);

        for &ai in &active {
            if out.len() >= MAX_JUMPS_PER_PAGE || pair_checks >= MAX_SWEEP_PAIR_CHECKS {
                break 'sweep;
            }
            pair_checks += 1;
            let a = segs[ai];
            if a.conn_idx == s.conn_idx {
                continue;
            }
            if a.max_y < s.min_y - eps || s.max_y < a.min_y - eps {
                continue;
            }

            // Order pair canonically by connector index (`lo.conn_idx < hi.conn_idx`)
            // so z-order and tie-breaks are invariant to sweep order.
            let (lo, hi) = if a.conn_idx < s.conn_idx { (a, s) } else { (s, a) };
            let Some((t_lo, t_hi, ix, iy)) = proper_intersection(lo.p0, lo.p1, hi.p0, hi.p1) else {
                continue;
            };

            let m_lo = meta.get(lo.conn_idx).copied().unwrap_or(ConnectorJumpMeta {
                route_order: lo.conn_idx,
                ..Default::default()
            });
            let m_hi = meta.get(hi.conn_idx).copied().unwrap_or(ConnectorJumpMeta {
                route_order: hi.conn_idx,
                ..Default::default()
            });

            let chosen = pick_jumper(lo, hi, t_lo, t_hi, m_lo, m_hi, opts.code);
            let Some((jumper_conn, jumper_seg, jumper_t)) = chosen else {
                continue;
            };

            if per_conn[jumper_conn] >= MAX_JUMPS_PER_CONNECTOR {
                continue;
            }
            per_conn[jumper_conn] += 1;
            out.push(LineJump {
                connector_idx: jumper_conn,
                seg_idx: jumper_seg,
                t: jumper_t,
                x: ix,
                y: iy,
            });
        }

        active.push(cur_idx);
    }

    out.sort_by(|a, b| {
        a.connector_idx
            .cmp(&b.connector_idx)
            .then_with(|| a.seg_idx.cmp(&b.seg_idx))
            .then_with(|| a.t.total_cmp(&b.t))
    });
    out
}

fn pick_jumper(
    lo: SweepSeg,
    hi: SweepSeg,
    t_lo: f64,
    t_hi: f64,
    m_lo: ConnectorJumpMeta,
    m_hi: ConnectorJumpMeta,
    page_code: JumpCode,
) -> Option<(usize, usize, f64)> {
    let lo_can_jump = m_lo.allow_jump && m_lo.code_override != Some(0) && m_hi.allow_be_jumped;
    let hi_can_jump = m_hi.allow_jump && m_hi.code_override != Some(0) && m_lo.allow_be_jumped;
    if !lo_can_jump && !hi_can_jump {
        return None;
    }

    // Resolve effective rule: per-shape non-zero override takes precedence over page default.
    let eff_code = match (m_hi.code_override, m_lo.code_override) {
        (Some(v), _) if v != 0 => JumpCode::from_u8(v),
        (_, Some(v)) if v != 0 => JumpCode::from_u8(v),
        _ => page_code,
    };

    let prefer_lo = match eff_code {
        JumpCode::None => return None,
        JumpCode::Horizontal => {
            let lo_dx = (lo.p1.0 - lo.p0.0).abs();
            let lo_dy = (lo.p1.1 - lo.p0.1).abs();
            let hi_dx = (hi.p1.0 - hi.p0.0).abs();
            let hi_dy = (hi.p1.1 - hi.p0.1).abs();
            let lo_horiz = lo_dx >= lo_dy;
            let hi_horiz = hi_dx >= hi_dy;
            if lo_horiz && !hi_horiz {
                true
            } else if hi_horiz && !lo_horiz {
                false
            } else {
                // Both horizontal or both vertical: higher z-order jumps.
                false
            }
        }
        JumpCode::Vertical => {
            let lo_dx = (lo.p1.0 - lo.p0.0).abs();
            let lo_dy = (lo.p1.1 - lo.p0.1).abs();
            let hi_dx = (hi.p1.0 - hi.p0.0).abs();
            let hi_dy = (hi.p1.1 - hi.p0.1).abs();
            let lo_vert = lo_dy > lo_dx;
            let hi_vert = hi_dy > hi_dx;
            if lo_vert && !hi_vert {
                true
            } else if hi_vert && !lo_vert {
                false
            } else {
                false
            }
        }
        JumpCode::LastRouted => m_lo.route_order > m_hi.route_order,
        JumpCode::DisplayOrder => false,       // top z-order (`hi`) jumps
        JumpCode::BottomDisplayOrder => true,  // bottom z-order (`lo`) jumps
    };

    if prefer_lo {
        lo_can_jump.then_some((lo.conn_idx, lo.seg_idx, t_lo))
    } else {
        hi_can_jump.then_some((hi.conn_idx, hi.seg_idx, t_hi))
    }
}

/// Lowers a connector polyline (`pts` in page inches) with its [`LineJump`] crossings
/// into [`PathStep`]s incorporating `Arc`, `Gap`, `Square`, `Triangle`, or `Sides2` bridges.
///
/// Works cleanly even if `pts` was shortened/trimmed at its endpoints for arrowheads
/// by projecting each jump point onto the matching polyline segment.
pub fn apply_jumps_to_polyline(
    pts: &[(f64, f64)],
    jumps: &[LineJump],
    style: JumpStyle,
    radius_in: f64,
) -> Vec<PathStep> {
    if pts.len() < 2 {
        return Vec::new();
    }
    let radius = if radius_in.is_finite() && radius_in > 1e-4 {
        radius_in.clamp(0.01, 0.5)
    } else {
        0.06
    };

    if jumps.is_empty() {
        let mut steps = Vec::with_capacity(pts.len());
        steps.push(PathStep::MoveTo(pts[0].0, pts[0].1));
        for &(x, y) in &pts[1..] {
            steps.push(PathStep::LineTo(x, y));
        }
        return steps;
    }

    // Group jumps onto segments of `pts` by nearest point projection.
    let seg_count = pts.len() - 1;
    let mut per_seg: Vec<Vec<f64>> = vec![Vec::new(); seg_count];

    for j in jumps {
        if !j.x.is_finite() || !j.y.is_finite() {
            continue;
        }
        let mut best: Option<(usize, f64, f64)> = None;
        for (si, w) in pts.windows(2).enumerate() {
            let dx = w[1].0 - w[0].0;
            let dy = w[1].1 - w[0].1;
            let len_sq = dx * dx + dy * dy;
            if len_sq < 1e-12 {
                continue;
            }
            let t = ((j.x - w[0].0) * dx + (j.y - w[0].1) * dy) / len_sq;
            if t <= 1e-4 || t >= 1.0 - 1e-4 {
                continue;
            }
            let px = w[0].0 + dx * t;
            let py = w[0].1 + dy * t;
            let dist = (j.x - px).hypot(j.y - py);
            if dist <= 1e-3 && best.is_none_or(|(_, _, bd)| dist < bd) {
                best = Some((si, t * len_sq.sqrt(), dist));
            }
        }
        if let Some((si, dist_along, _)) = best {
            per_seg[si].push(dist_along);
        }
    }

    let mut steps = Vec::with_capacity(pts.len() + jumps.len() * 4);
    steps.push(PathStep::MoveTo(pts[0].0, pts[0].1));

    for (si, w) in pts.windows(2).enumerate() {
        let p0 = w[0];
        let p1 = w[1];
        let dx = p1.0 - p0.0;
        let dy = p1.1 - p0.1;
        let seg_len = dx.hypot(dy);
        if seg_len < 1e-9 || per_seg[si].is_empty() {
            steps.push(PathStep::LineTo(p1.0, p1.1));
            continue;
        }

        let ux = dx / seg_len;
        let uy = dy / seg_len;
        // Canonical bridge normal: horizontal segments always arch +Y (up in Visio Y-up),
        // vertical segments always arch -X (left), independent of travel direction.
        let mut nx = -uy;
        let mut ny = ux;
        if ux.abs() >= uy.abs() {
            if ny < 0.0 {
                nx = -nx;
                ny = -ny;
            }
        } else if nx > 0.0 {
            nx = -nx;
            ny = -ny;
        }

        let js = &mut per_seg[si];
        js.sort_by(|a, b| a.total_cmp(b));

        let mut cursor = 0.0_f64;
        for &center_s in js.iter() {
            let max_r = (center_s - cursor - 1e-4).min(seg_len - center_s - 1e-4);
            if max_r < 0.005 {
                continue;
            }
            let r = radius.min(max_r);
            let s0 = center_s - r;
            let s1 = center_s + r;
            let a = (p0.0 + ux * s0, p0.1 + uy * s0);
            let b = (p0.0 + ux * s1, p0.1 + uy * s1);
            let c = (p0.0 + ux * center_s, p0.1 + uy * center_s);

            if s0 > cursor + 1e-6 {
                steps.push(PathStep::LineTo(a.0, a.1));
            }
            match style {
                JumpStyle::Arc => {
                    let peak = (c.0 + nx * r, c.1 + ny * r);
                    let k = K_CIRCLE * r;
                    steps.push(PathStep::CubicTo(
                        a.0 + nx * k,
                        a.1 + ny * k,
                        peak.0 - ux * k,
                        peak.1 - uy * k,
                        peak.0,
                        peak.1,
                    ));
                    steps.push(PathStep::CubicTo(
                        peak.0 + ux * k,
                        peak.1 + uy * k,
                        b.0 + nx * k,
                        b.1 + ny * k,
                        b.0,
                        b.1,
                    ));
                }
                JumpStyle::Gap => {
                    steps.push(PathStep::MoveTo(b.0, b.1));
                }
                JumpStyle::Square => {
                    steps.push(PathStep::LineTo(a.0 + nx * r, a.1 + ny * r));
                    steps.push(PathStep::LineTo(b.0 + nx * r, b.1 + ny * r));
                    steps.push(PathStep::LineTo(b.0, b.1));
                }
                JumpStyle::Triangle => {
                    steps.push(PathStep::LineTo(c.0 + nx * r, c.1 + ny * r));
                    steps.push(PathStep::LineTo(b.0, b.1));
                }
                JumpStyle::Sides2 => {
                    let h = r * 0.5;
                    steps.push(PathStep::LineTo(c.0 - ux * h + nx * r, c.1 - uy * h + ny * r));
                    steps.push(PathStep::LineTo(c.0 + ux * h + nx * r, c.1 + uy * h + ny * r));
                    steps.push(PathStep::LineTo(b.0, b.1));
                }
            }
            cursor = s1;
        }
        if seg_len > cursor + 1e-6 {
            steps.push(PathStep::LineTo(p1.0, p1.1));
        }
    }

    steps
}

fn proper_intersection(
    a0: (f64, f64),
    a1: (f64, f64),
    b0: (f64, f64),
    b1: (f64, f64),
) -> Option<(f64, f64, f64, f64)> {
    let dax = a1.0 - a0.0;
    let day = a1.1 - a0.1;
    let dbx = b1.0 - b0.0;
    let dby = b1.1 - b0.1;
    let denom = dax * dby - day * dbx;
    if denom.abs() < 1e-9 {
        return None;
    }
    let rx = b0.0 - a0.0;
    let ry = b0.1 - a0.1;
    let ta = (rx * dby - ry * dbx) / denom;
    let tb = (rx * day - ry * dax) / denom;
    let eps = 1e-3;
    if ta > eps && ta < 1.0 - eps && tb > eps && tb < 1.0 - eps {
        Some((ta, tb, a0.0 + ta * dax, a0.1 + ta * day))
    } else {
        None
    }
}
