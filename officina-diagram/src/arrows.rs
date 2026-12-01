//! Visio arrowhead marker lowering (`docs/spec/officina-diagram.md` §6.1, D2).
//!
//! Converts Visio's `BeginArrow`/`EndArrow` style index (`0..=45`) and size
//! (`0..=6`) into filled and/or stroked vector paths positioned at a polyline
//! endpoint, plus the shaft trim distance so thick strokes never poke through
//! pointed tips.

use crate::geom::{FillRule, PathStep, VecPath};

/// Geometry generated for a single arrowhead endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct ArrowGeometry {
    /// Filled marker body (triangle, diamond, stealth, circle, etc.).
    pub fill: Option<VecPath>,
    /// Stroked marker strokes (open chevron, crow's-foot, UML hollow heads, etc.).
    pub stroke: Option<VecPath>,
    /// Distance (inches) to shorten the connector shaft back from `tip`.
    pub trim_in: f64,
}

/// Maps Visio `BeginArrowSize`/`EndArrowSize` (`0..=6`) to a length scale factor.
pub fn arrow_size_scale(size_id: u8) -> f64 {
    match size_id {
        0 => 0.65,
        1 => 0.85,
        2 => 1.0,
        3 => 1.25,
        4 => 1.6,
        5 => 2.1,
        _ => 2.75,
    }
}

/// Builds an arrowhead at `tip` pointing along unit-ish vector `dir`
/// (from the shaft toward `tip`), scaled to `stroke_w_in` and `size_id`.
pub fn build_arrow(
    style_id: u8,
    size_id: u8,
    tip: (f64, f64),
    dir: (f64, f64),
    stroke_w_in: f64,
) -> Option<ArrowGeometry> {
    if style_id == 0 {
        return None;
    }
    let len = dir.0.hypot(dir.1);
    if !len.is_finite() || len < 1e-9 {
        return None;
    }
    let ux = dir.0 / len;
    let uy = dir.1 / len;
    let nx = -uy;
    let ny = ux;
    let base = (stroke_w_in.max(1.0 / 72.0) * 6.5).max(0.08);
    let scale = arrow_size_scale(size_id);
    let l = base * scale;
    let hw = l * 0.45;
    let pt = |back: f64, side: f64| (tip.0 - ux * back + nx * side, tip.1 - uy * back + ny * side);

    match style_id {
        // 1: open chevron; 2,3,4,5,13: classic / filled triangle / stealth.
        1 => {
            let p1 = pt(l, hw);
            let p2 = pt(l, -hw);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(VecPath {
                    steps: vec![PathStep::MoveTo(p1.0, p1.1), PathStep::LineTo(tip.0, tip.1), PathStep::LineTo(p2.0, p2.1)],
                    filled: false,
                    stroked: true,
                    fill_rule: FillRule::EvenOdd,
                }),
                trim_in: stroke_w_in * 0.5,
            })
        }
        // 5: stealth / barbed filled arrow.
        5 => {
            let p1 = pt(l * 1.15, hw);
            let notch = pt(l * 0.78, 0.0);
            let p2 = pt(l * 1.15, -hw);
            Some(ArrowGeometry {
                fill: Some(VecPath {
                    steps: vec![
                        PathStep::MoveTo(tip.0, tip.1),
                        PathStep::LineTo(p1.0, p1.1),
                        PathStep::LineTo(notch.0, notch.1),
                        PathStep::LineTo(p2.0, p2.1),
                        PathStep::Close,
                    ],
                    filled: true,
                    stroked: false,
                    fill_rule: FillRule::EvenOdd,
                }),
                stroke: None,
                trim_in: l * 0.78,
            })
        }
        // 10 / 20: filled / hollow circle.
        10 | 20 => {
            let r = hw * 0.85;
            let c = pt(r, 0.0);
            let k = 0.552_284_749_830_793_6 * r;
            let p0 = (c.0 + ux * r, c.1 + uy * r);
            let p1 = (c.0 + nx * r, c.1 + ny * r);
            let p2 = (c.0 - ux * r, c.1 - uy * r);
            let p3 = (c.0 - nx * r, c.1 - ny * r);
            let path = VecPath {
                steps: vec![
                    PathStep::MoveTo(p0.0, p0.1),
                    PathStep::CubicTo(p0.0 + nx * k, p0.1 + ny * k, p1.0 + ux * k, p1.1 + uy * k, p1.0, p1.1),
                    PathStep::CubicTo(p1.0 - ux * k, p1.1 - uy * k, p2.0 + nx * k, p2.1 + ny * k, p2.0, p2.1),
                    PathStep::CubicTo(p2.0 - nx * k, p2.1 - ny * k, p3.0 - ux * k, p3.1 - uy * k, p3.0, p3.1),
                    PathStep::CubicTo(p3.0 + ux * k, p3.1 + uy * k, p0.0 - nx * k, p0.1 - ny * k, p0.0, p0.1),
                    PathStep::Close,
                ],
                filled: style_id == 10,
                stroked: style_id == 20,
                fill_rule: FillRule::EvenOdd,
            };
            Some(ArrowGeometry {
                fill: (style_id == 10).then(|| path.clone()),
                stroke: (style_id == 20).then_some(path),
                trim_in: if style_id == 20 { 2.0 * r } else { r },
            })
        }
        // 11 / 22: filled / hollow diamond (UML composition / aggregation).
        11 | 22 => {
            let p1 = pt(l * 0.65, hw);
            let p2 = pt(l * 1.3, 0.0);
            let p3 = pt(l * 0.65, -hw);
            let path = VecPath {
                steps: vec![
                    PathStep::MoveTo(tip.0, tip.1),
                    PathStep::LineTo(p1.0, p1.1),
                    PathStep::LineTo(p2.0, p2.1),
                    PathStep::LineTo(p3.0, p3.1),
                    PathStep::Close,
                ],
                filled: style_id == 11,
                stroked: style_id == 22,
                fill_rule: FillRule::EvenOdd,
            };
            Some(ArrowGeometry {
                fill: (style_id == 11).then(|| path.clone()),
                stroke: (style_id == 22).then_some(path),
                trim_in: l * 1.3,
            })
        }
        // 16: hollow triangle (UML inheritance).
        16 => {
            let p1 = pt(l, hw);
            let p2 = pt(l, -hw);
            let path = VecPath {
                steps: vec![
                    PathStep::MoveTo(tip.0, tip.1),
                    PathStep::LineTo(p1.0, p1.1),
                    PathStep::LineTo(p2.0, p2.1),
                    PathStep::Close,
                ],
                filled: false,
                stroked: true,
                fill_rule: FillRule::EvenOdd,
            };
            Some(ArrowGeometry { fill: None, stroke: Some(path), trim_in: l })
        }
        // 24..=29: crow's-foot / ERD ticks (baseline; D2 expands full 0..=45 catalog).
        24..=29 => {
            let b = pt(l, 0.0);
            let t1 = pt(0.0, hw);
            let t2 = pt(0.0, -hw);
            let bar1 = pt(l * 0.7, hw);
            let bar2 = pt(l * 0.7, -hw);
            let mut steps = vec![
                PathStep::MoveTo(bar1.0, bar1.1),
                PathStep::LineTo(bar2.0, bar2.1),
            ];
            if style_id >= 26 {
                steps.extend([
                    PathStep::MoveTo(b.0, b.1),
                    PathStep::LineTo(t1.0, t1.1),
                    PathStep::MoveTo(b.0, b.1),
                    PathStep::LineTo(t2.0, t2.1),
                ]);
            }
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(VecPath { steps, filled: false, stroked: true, fill_rule: FillRule::EvenOdd }),
                trim_in: 0.0,
            })
        }
        // Default filled triangle (style 4 and any other non-zero Visio marker ID).
        _ => {
            let p1 = pt(l, hw);
            let p2 = pt(l, -hw);
            Some(ArrowGeometry {
                fill: Some(VecPath {
                    steps: vec![
                        PathStep::MoveTo(tip.0, tip.1),
                        PathStep::LineTo(p1.0, p1.1),
                        PathStep::LineTo(p2.0, p2.1),
                        PathStep::Close,
                    ],
                    filled: true,
                    stroked: false,
                    fill_rule: FillRule::EvenOdd,
                }),
                stroke: None,
                trim_in: l * 0.85,
            })
        }
    }
}

/// Trims `trim_start` from the beginning and `trim_end` from the end of an open polyline.
pub fn trim_polyline(pts: &[(f64, f64)], trim_start: f64, trim_end: f64) -> Vec<(f64, f64)> {
    if pts.len() < 2 {
        return pts.to_vec();
    }
    let mut out = pts.to_vec();
    if trim_start > 1e-9 {
        let mut rem = trim_start;
        while out.len() >= 2 && rem > 0.0 {
            let dx = out[1].0 - out[0].0;
            let dy = out[1].1 - out[0].1;
            let d = dx.hypot(dy);
            if d > rem + 1e-9 {
                let t = rem / d;
                out[0] = (out[0].0 + dx * t, out[0].1 + dy * t);
                break;
            }
            rem -= d;
            out.remove(0);
        }
    }
    if trim_end > 1e-9 {
        let mut rem = trim_end;
        while out.len() >= 2 && rem > 0.0 {
            let n = out.len();
            let dx = out[n - 2].0 - out[n - 1].0;
            let dy = out[n - 2].1 - out[n - 1].1;
            let d = dx.hypot(dy);
            if d > rem + 1e-9 {
                let t = rem / d;
                out[n - 1] = (out[n - 1].0 + dx * t, out[n - 1].1 + dy * t);
                break;
            }
            rem -= d;
            out.pop();
        }
    }
    out
}
