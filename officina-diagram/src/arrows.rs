//! Visio arrowhead marker lowering & line dash pattern table
//! (`docs/spec/officina-diagram.md` §5.4, §6.1, D2).
//!
//! Converts Visio's `BeginArrow`/`EndArrow` style index (`0..=45`) and size
//! (`0..=6`) into filled and/or stroked vector paths positioned at a path
//! endpoint, plus the shaft trim distance so thick strokes never poke through
//! pointed tips or intrude into hollow heads. Also provides the full 24-entry
//! Visio line dash pattern table (`0..=23`) scaled with stroke width.

use crate::geom::{FillRule, PathStep, VecPath};
use crate::model::DashPattern;

/// Maximum defined Visio arrowhead style index (`0` = none, `1..=45`).
pub const MAX_ARROW_STYLE: u8 = 45;

/// Number of Visio built-in line patterns (`0..=23`: `0` = none, `1` = solid, `2..=23` = dashes/dots).
pub const VISIO_LINE_PATTERN_COUNT: usize = 24;

/// Cubic Bézier handle constant for a 90° circular arc.
const K_CIRCLE: f64 = 0.552_284_749_830_793_6;

/// Geometry generated for a single arrowhead endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct ArrowGeometry {
    /// Filled marker body (triangle, diamond, stealth, circle, square, etc.).
    pub fill: Option<VecPath>,
    /// Stroked marker strokes (open chevron, crow's-foot, UML hollow heads, bars, etc.).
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

/// Human-readable clean-room label for Visio arrowhead style `0..=45`.
pub fn arrow_name(style_id: u8) -> &'static str {
    match style_id {
        0 => "None",
        1 => "Open Chevron",
        2 => "Narrow Filled Triangle",
        3 => "Classic Filled Triangle",
        4 => "Filled Triangle",
        5 => "Stealth Filled",
        6 => "Curved-Back Filled",
        7 => "Half Filled Upper",
        8 => "Half Filled Lower",
        9 => "Perpendicular Bar",
        10 => "Filled Circle",
        11 => "Filled Diamond",
        12 => "Narrow Open Chevron",
        13 => "Wide Filled Stealth",
        14 => "Curved Open Chevron",
        15 => "Narrow Hollow Triangle",
        16 => "Hollow Triangle (UML Inheritance)",
        17 => "Hollow Stealth",
        18 => "Curved-Back Hollow",
        19 => "Open Half Chevron",
        20 => "Hollow Circle",
        21 => "Hollow Square",
        22 => "Hollow Diamond (UML Aggregation)",
        23 => "Architectural Slash",
        24 => "ERD One",
        25 => "ERD One and Only One",
        26 => "ERD Many (Crow's Foot)",
        27 => "ERD One or Many",
        28 => "ERD Zero or One",
        29 => "ERD Zero or Many",
        30 => "Filled Square",
        31 => "Wide Filled Pointer",
        32 => "Wide Hollow Pointer",
        33 => "Double Filled Triangle",
        34 => "Double Hollow Triangle",
        35 => "Double Open Chevron",
        36 => "Filled Triangle + Bar",
        37 => "Hollow Triangle + Bar",
        38 => "Filled Circle + Bar",
        39 => "Target Cross Circle",
        40 => "Filled Diamond + Bar",
        41 => "Hollow Diamond + Bar",
        42 => "Double Bar",
        43 => "Filled Bowtie",
        44 => "Hollow Bowtie",
        45 => "Bullseye",
        _ => "Filled Triangle",
    }
}

/// Builds an arrowhead at `tip` pointing along vector `dir`
/// (from the shaft toward `tip`), scaled to `stroke_w_in` and `size_id`.
///
/// Covers all 45 Visio `BeginArrow`/`EndArrow` styles (`1..=45`, `0` = `None`).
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
    if !tip.0.is_finite() || !tip.1.is_finite() || !dir.0.is_finite() || !dir.1.is_finite() || !stroke_w_in.is_finite() {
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
    let sw = stroke_w_in.max(1.0 / 72.0);
    let l = arrow_head_length(size_id, stroke_w_in)?;
    let hw = l * 0.45;
    let pt = |back: f64, side: f64| (tip.0 - ux * back + nx * side, tip.1 - uy * back + ny * side);

    let circle_steps = |center: (f64, f64), r: f64| -> Vec<PathStep> {
        let k = K_CIRCLE * r;
        let p0 = (center.0 + ux * r, center.1 + uy * r);
        let p1 = (center.0 + nx * r, center.1 + ny * r);
        let p2 = (center.0 - ux * r, center.1 - uy * r);
        let p3 = (center.0 - nx * r, center.1 - ny * r);
        vec![
            PathStep::MoveTo(p0.0, p0.1),
            PathStep::CubicTo(p0.0 + nx * k, p0.1 + ny * k, p1.0 + ux * k, p1.1 + uy * k, p1.0, p1.1),
            PathStep::CubicTo(p1.0 - ux * k, p1.1 - uy * k, p2.0 + nx * k, p2.1 + ny * k, p2.0, p2.1),
            PathStep::CubicTo(p2.0 - nx * k, p2.1 - ny * k, p3.0 - ux * k, p3.1 - uy * k, p3.0, p3.1),
            PathStep::CubicTo(p3.0 + ux * k, p3.1 + uy * k, p0.0 - nx * k, p0.1 - ny * k, p0.0, p0.1),
            PathStep::Close,
        ]
    };

    let filled_path = |steps: Vec<PathStep>| VecPath {
        steps,
        filled: true,
        stroked: false,
        fill_rule: FillRule::NonZero,
    };

    let stroked_path = |steps: Vec<PathStep>| VecPath {
        steps,
        filled: false,
        stroked: true,
        fill_rule: FillRule::EvenOdd,
    };

    let tri_steps = |tip_back: f64, depth: f64, half_w: f64| -> Vec<PathStep> {
        let t = pt(tip_back, 0.0);
        let p1 = pt(tip_back + depth, half_w);
        let p2 = pt(tip_back + depth, -half_w);
        vec![
            PathStep::MoveTo(t.0, t.1),
            PathStep::LineTo(p1.0, p1.1),
            PathStep::LineTo(p2.0, p2.1),
            PathStep::Close,
        ]
    };

    let stealth_steps = |tip_back: f64, depth: f64, notch_depth: f64, half_w: f64| -> Vec<PathStep> {
        let t = pt(tip_back, 0.0);
        let p1 = pt(tip_back + depth, half_w);
        let n = pt(tip_back + notch_depth, 0.0);
        let p2 = pt(tip_back + depth, -half_w);
        vec![
            PathStep::MoveTo(t.0, t.1),
            PathStep::LineTo(p1.0, p1.1),
            PathStep::LineTo(n.0, n.1),
            PathStep::LineTo(p2.0, p2.1),
            PathStep::Close,
        ]
    };

    let diamond_steps = |tip_back: f64, half_len: f64, half_w: f64| -> Vec<PathStep> {
        let p0 = pt(tip_back, 0.0);
        let p1 = pt(tip_back + half_len, half_w);
        let p2 = pt(tip_back + half_len * 2.0, 0.0);
        let p3 = pt(tip_back + half_len, -half_w);
        vec![
            PathStep::MoveTo(p0.0, p0.1),
            PathStep::LineTo(p1.0, p1.1),
            PathStep::LineTo(p2.0, p2.1),
            PathStep::LineTo(p3.0, p3.1),
            PathStep::Close,
        ]
    };

    let square_steps = |tip_back: f64, side_len: f64| -> Vec<PathStep> {
        let h = side_len * 0.5;
        let p0 = pt(tip_back, h);
        let p1 = pt(tip_back + side_len, h);
        let p2 = pt(tip_back + side_len, -h);
        let p3 = pt(tip_back, -h);
        vec![
            PathStep::MoveTo(p0.0, p0.1),
            PathStep::LineTo(p1.0, p1.1),
            PathStep::LineTo(p2.0, p2.1),
            PathStep::LineTo(p3.0, p3.1),
            PathStep::Close,
        ]
    };

    match style_id {
        // 1: Open chevron.
        1 => {
            let p1 = pt(l, hw);
            let p2 = pt(l, -hw);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(p1.0, p1.1),
                    PathStep::LineTo(tip.0, tip.1),
                    PathStep::LineTo(p2.0, p2.1),
                ])),
                trim_in: sw * 0.75,
            })
        }
        // 2: Narrow filled triangle (slim dart).
        2 => Some(ArrowGeometry {
            fill: Some(filled_path(tri_steps(0.0, l * 1.1, hw * 0.65))),
            stroke: None,
            trim_in: l * 0.95,
        }),
        // 3: Classic filled triangle (compact).
        3 => Some(ArrowGeometry {
            fill: Some(filled_path(tri_steps(0.0, l * 0.9, hw * 0.85))),
            stroke: None,
            trim_in: l * 0.78,
        }),
        // 4: Standard filled triangle (Visio default connector arrow).
        4 => Some(ArrowGeometry {
            fill: Some(filled_path(tri_steps(0.0, l, hw))),
            stroke: None,
            trim_in: l * 0.85,
        }),
        // 5: Stealth / barbed filled arrow.
        5 => Some(ArrowGeometry {
            fill: Some(filled_path(stealth_steps(0.0, l * 1.15, l * 0.78, hw))),
            stroke: None,
            trim_in: l * 0.76,
        }),
        // 6: Curved-back filled arrow.
        6 => {
            let p1 = pt(l * 1.1, hw);
            let c1 = pt(l * 0.78, hw * 0.45);
            let c2 = pt(l * 0.78, -hw * 0.45);
            let p2 = pt(l * 1.1, -hw);
            Some(ArrowGeometry {
                fill: Some(filled_path(vec![
                    PathStep::MoveTo(tip.0, tip.1),
                    PathStep::LineTo(p1.0, p1.1),
                    PathStep::CubicTo(c1.0, c1.1, c2.0, c2.1, p2.0, p2.1),
                    PathStep::Close,
                ])),
                stroke: None,
                trim_in: l * 0.82,
            })
        }
        // 7: Filled upper half-arrow.
        7 => {
            let p1 = pt(l, hw);
            let p2 = pt(l, 0.0);
            Some(ArrowGeometry {
                fill: Some(filled_path(vec![
                    PathStep::MoveTo(tip.0, tip.1),
                    PathStep::LineTo(p1.0, p1.1),
                    PathStep::LineTo(p2.0, p2.1),
                    PathStep::Close,
                ])),
                stroke: None,
                trim_in: l * 0.85,
            })
        }
        // 8: Filled lower half-arrow.
        8 => {
            let p1 = pt(l, 0.0);
            let p2 = pt(l, -hw);
            Some(ArrowGeometry {
                fill: Some(filled_path(vec![
                    PathStep::MoveTo(tip.0, tip.1),
                    PathStep::LineTo(p1.0, p1.1),
                    PathStep::LineTo(p2.0, p2.1),
                    PathStep::Close,
                ])),
                stroke: None,
                trim_in: l * 0.85,
            })
        }
        // 9: Perpendicular bar at tip.
        9 => {
            let p1 = pt(0.0, hw * 1.1);
            let p2 = pt(0.0, -hw * 1.1);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![PathStep::MoveTo(p1.0, p1.1), PathStep::LineTo(p2.0, p2.1)])),
                trim_in: sw * 0.5,
            })
        }
        // 10: Filled circle / dot.
        10 => {
            let r = hw * 0.85;
            let c = pt(r, 0.0);
            Some(ArrowGeometry {
                fill: Some(filled_path(circle_steps(c, r))),
                stroke: None,
                trim_in: r,
            })
        }
        // 11: Filled diamond (UML composition).
        11 => Some(ArrowGeometry {
            fill: Some(filled_path(diamond_steps(0.0, l * 0.65, hw))),
            stroke: None,
            trim_in: l * 1.25,
        }),
        // 12: Narrow open chevron.
        12 => {
            let p1 = pt(l * 1.1, hw * 0.65);
            let p2 = pt(l * 1.1, -hw * 0.65);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(p1.0, p1.1),
                    PathStep::LineTo(tip.0, tip.1),
                    PathStep::LineTo(p2.0, p2.1),
                ])),
                trim_in: sw * 0.85,
            })
        }
        // 13: Wide filled stealth / sharp pointer.
        13 => Some(ArrowGeometry {
            fill: Some(filled_path(stealth_steps(0.0, l * 1.25, l * 0.65, hw * 1.2))),
            stroke: None,
            trim_in: l * 0.62,
        }),
        // 14: Curved open chevron.
        14 => {
            let p1 = pt(l, hw * 1.1);
            let c1 = pt(l * 0.45, hw * 0.45);
            let c2 = pt(l * 0.45, -hw * 0.45);
            let p2 = pt(l, -hw * 1.1);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(p1.0, p1.1),
                    PathStep::CubicTo(c1.0, c1.1, tip.0, tip.1, tip.0, tip.1),
                    PathStep::CubicTo(tip.0, tip.1, c2.0, c2.1, p2.0, p2.1),
                ])),
                trim_in: sw * 0.75,
            })
        }
        // 15: Narrow hollow triangle.
        15 => Some(ArrowGeometry {
            fill: None,
            stroke: Some(stroked_path(tri_steps(0.0, l * 1.1, hw * 0.65))),
            trim_in: l * 1.1,
        }),
        // 16: Hollow triangle (UML inheritance / generalization).
        16 => Some(ArrowGeometry {
            fill: None,
            stroke: Some(stroked_path(tri_steps(0.0, l, hw))),
            trim_in: l,
        }),
        // 17: Hollow stealth.
        17 => Some(ArrowGeometry {
            fill: None,
            stroke: Some(stroked_path(stealth_steps(0.0, l * 1.15, l * 0.78, hw))),
            trim_in: l * 0.78,
        }),
        // 18: Curved-back hollow triangle.
        18 => {
            let p1 = pt(l * 1.1, hw);
            let c1 = pt(l * 0.78, hw * 0.45);
            let c2 = pt(l * 0.78, -hw * 0.45);
            let p2 = pt(l * 1.1, -hw);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(tip.0, tip.1),
                    PathStep::LineTo(p1.0, p1.1),
                    PathStep::CubicTo(c1.0, c1.1, c2.0, c2.1, p2.0, p2.1),
                    PathStep::Close,
                ])),
                trim_in: l * 0.86,
            })
        }
        // 19: Open half chevron (upper wing).
        19 => {
            let p1 = pt(l, hw);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![PathStep::MoveTo(p1.0, p1.1), PathStep::LineTo(tip.0, tip.1)])),
                trim_in: sw * 0.5,
            })
        }
        // 20: Hollow circle.
        20 => {
            let r = hw * 0.85;
            let c = pt(r, 0.0);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(circle_steps(c, r))),
                trim_in: 2.0 * r,
            })
        }
        // 21: Hollow square.
        21 => {
            let side = hw * 1.65;
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(square_steps(0.0, side))),
                trim_in: side,
            })
        }
        // 22: Hollow diamond (UML aggregation).
        22 => Some(ArrowGeometry {
            fill: None,
            stroke: Some(stroked_path(diamond_steps(0.0, l * 0.65, hw))),
            trim_in: l * 1.3,
        }),
        // 23: Single 45° architectural / dimension slash.
        23 => {
            let p1 = pt(-hw * 0.75, hw * 0.75);
            let p2 = pt(hw * 0.75, -hw * 0.75);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![PathStep::MoveTo(p1.0, p1.1), PathStep::LineTo(p2.0, p2.1)])),
                trim_in: 0.0,
            })
        }
        // 24: ERD One (single perpendicular bar back from tip).
        24 => {
            let b1 = pt(l * 0.65, hw);
            let b2 = pt(l * 0.65, -hw);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![PathStep::MoveTo(b1.0, b1.1), PathStep::LineTo(b2.0, b2.1)])),
                trim_in: 0.0,
            })
        }
        // 25: ERD One and only one (double perpendicular bars).
        25 => {
            let a1 = pt(l * 0.45, hw);
            let a2 = pt(l * 0.45, -hw);
            let b1 = pt(l * 0.85, hw);
            let b2 = pt(l * 0.85, -hw);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(a1.0, a1.1),
                    PathStep::LineTo(a2.0, a2.1),
                    PathStep::MoveTo(b1.0, b1.1),
                    PathStep::LineTo(b2.0, b2.1),
                ])),
                trim_in: 0.0,
            })
        }
        // 26: ERD Many (crow's foot fanning to tip).
        26 => {
            let pivot = pt(l * 0.9, 0.0);
            let t1 = pt(0.0, hw * 1.15);
            let t2 = pt(0.0, -hw * 1.15);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(pivot.0, pivot.1),
                    PathStep::LineTo(t1.0, t1.1),
                    PathStep::MoveTo(pivot.0, pivot.1),
                    PathStep::LineTo(t2.0, t2.1),
                ])),
                trim_in: 0.0,
            })
        }
        // 27: ERD One or many (perpendicular bar + crow's foot).
        27 => {
            let pivot = pt(l * 0.9, 0.0);
            let t1 = pt(0.0, hw * 1.15);
            let t2 = pt(0.0, -hw * 1.15);
            let b1 = pt(l * 0.9, hw);
            let b2 = pt(l * 0.9, -hw);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(b1.0, b1.1),
                    PathStep::LineTo(b2.0, b2.1),
                    PathStep::MoveTo(pivot.0, pivot.1),
                    PathStep::LineTo(t1.0, t1.1),
                    PathStep::MoveTo(pivot.0, pivot.1),
                    PathStep::LineTo(t2.0, t2.1),
                ])),
                trim_in: 0.0,
            })
        }
        // 28: ERD Zero or one (hollow circle + perpendicular bar).
        28 => {
            let r = hw * 0.65;
            let bar_x = l * 0.45;
            let c = pt(bar_x + r + l * 0.25, 0.0);
            let b1 = pt(bar_x, hw);
            let b2 = pt(bar_x, -hw);
            let mut steps = vec![
                PathStep::MoveTo(b1.0, b1.1),
                PathStep::LineTo(b2.0, b2.1),
                // Short shaft segment between circle front and tip so circle stays hollow.
                PathStep::MoveTo(tip.0, tip.1),
                PathStep::LineTo(c.0 + ux * r, c.1 + uy * r),
            ];
            steps.extend(circle_steps(c, r));
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(steps)),
                trim_in: bar_x + 2.0 * r + l * 0.25,
            })
        }
        // 29: ERD Zero or many (hollow circle + crow's foot).
        29 => {
            let r = hw * 0.65;
            let pivot_x = l * 0.85;
            let pivot = pt(pivot_x, 0.0);
            let t1 = pt(0.0, hw * 1.15);
            let t2 = pt(0.0, -hw * 1.15);
            let c = pt(pivot_x + r, 0.0);
            let mut steps = vec![
                PathStep::MoveTo(pivot.0, pivot.1),
                PathStep::LineTo(tip.0, tip.1),
                PathStep::MoveTo(pivot.0, pivot.1),
                PathStep::LineTo(t1.0, t1.1),
                PathStep::MoveTo(pivot.0, pivot.1),
                PathStep::LineTo(t2.0, t2.1),
            ];
            steps.extend(circle_steps(c, r));
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(steps)),
                trim_in: pivot_x + 2.0 * r,
            })
        }
        // 30: Filled square.
        30 => {
            let side = hw * 1.65;
            Some(ArrowGeometry {
                fill: Some(filled_path(square_steps(0.0, side))),
                stroke: None,
                trim_in: side * 0.85,
            })
        }
        // 31: Wide filled pointer.
        31 => Some(ArrowGeometry {
            fill: Some(filled_path(tri_steps(0.0, l * 0.85, hw * 1.3))),
            stroke: None,
            trim_in: l * 0.72,
        }),
        // 32: Wide hollow pointer.
        32 => Some(ArrowGeometry {
            fill: None,
            stroke: Some(stroked_path(tri_steps(0.0, l * 0.85, hw * 1.3))),
            trim_in: l * 0.85,
        }),
        // 33: Double filled triangles.
        33 => {
            let d = l * 0.72;
            let mut steps = tri_steps(0.0, d, hw * 0.9);
            steps.extend(tri_steps(d * 0.95, d, hw * 0.9));
            Some(ArrowGeometry {
                fill: Some(filled_path(steps)),
                stroke: None,
                trim_in: d * 1.8,
            })
        }
        // 34: Double hollow triangles.
        34 => {
            let d = l * 0.72;
            let mut steps = tri_steps(0.0, d, hw * 0.9);
            steps.extend(tri_steps(d, d, hw * 0.9));
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(steps)),
                trim_in: d * 2.0,
            })
        }
        // 35: Double open chevrons.
        35 => {
            let d = l * 0.7;
            let a1 = pt(d, hw);
            let a2 = pt(d, -hw);
            let t2 = pt(d * 0.75, 0.0);
            let b1 = pt(d * 1.75, hw);
            let b2 = pt(d * 1.75, -hw);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(a1.0, a1.1),
                    PathStep::LineTo(tip.0, tip.1),
                    PathStep::LineTo(a2.0, a2.1),
                    PathStep::MoveTo(b1.0, b1.1),
                    PathStep::LineTo(t2.0, t2.1),
                    PathStep::LineTo(b2.0, b2.1),
                ])),
                trim_in: sw * 0.75,
            })
        }
        // 36: Filled triangle + perpendicular stop bar at tip.
        36 => {
            let bar1 = pt(0.0, hw * 1.1);
            let bar2 = pt(0.0, -hw * 1.1);
            Some(ArrowGeometry {
                fill: Some(filled_path(tri_steps(sw * 0.5, l, hw))),
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(bar1.0, bar1.1),
                    PathStep::LineTo(bar2.0, bar2.1),
                ])),
                trim_in: l * 0.85 + sw * 0.5,
            })
        }
        // 37: Hollow triangle + perpendicular stop bar at tip.
        37 => {
            let bar1 = pt(0.0, hw * 1.1);
            let bar2 = pt(0.0, -hw * 1.1);
            let mut steps = tri_steps(sw * 0.5, l, hw);
            steps.extend([PathStep::MoveTo(bar1.0, bar1.1), PathStep::LineTo(bar2.0, bar2.1)]);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(steps)),
                trim_in: l + sw * 0.5,
            })
        }
        // 38: Filled circle + perpendicular bar behind circle.
        38 => {
            let r = hw * 0.8;
            let c = pt(r, 0.0);
            let b1 = pt(2.0 * r + l * 0.25, hw);
            let b2 = pt(2.0 * r + l * 0.25, -hw);
            Some(ArrowGeometry {
                fill: Some(filled_path(circle_steps(c, r))),
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(b1.0, b1.1),
                    PathStep::LineTo(b2.0, b2.1),
                ])),
                trim_in: r,
            })
        }
        // 39: Hollow circle + cross / target.
        39 => {
            let r = hw * 0.9;
            let c = pt(r, 0.0);
            let mut steps = circle_steps(c, r);
            steps.extend([
                PathStep::MoveTo(c.0 - ux * r, c.1 - uy * r),
                PathStep::LineTo(c.0 + ux * r, c.1 + uy * r),
                PathStep::MoveTo(c.0 - nx * r, c.1 - ny * r),
                PathStep::LineTo(c.0 + nx * r, c.1 + ny * r),
            ]);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(steps)),
                trim_in: 2.0 * r,
            })
        }
        // 40: Filled diamond + perpendicular bar.
        40 => {
            let b1 = pt(l * 1.35, hw);
            let b2 = pt(l * 1.35, -hw);
            Some(ArrowGeometry {
                fill: Some(filled_path(diamond_steps(0.0, l * 0.55, hw * 0.95))),
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(b1.0, b1.1),
                    PathStep::LineTo(b2.0, b2.1),
                ])),
                trim_in: l * 1.05,
            })
        }
        // 41: Hollow diamond + perpendicular bar.
        41 => {
            let b1 = pt(l * 1.35, hw);
            let b2 = pt(l * 1.35, -hw);
            let mut steps = diamond_steps(0.0, l * 0.55, hw * 0.95);
            steps.extend([
                PathStep::MoveTo(b1.0, b1.1),
                PathStep::LineTo(b2.0, b2.1),
                PathStep::MoveTo(tip.0 - ux * (l * 1.1), tip.1 - uy * (l * 1.1)),
                PathStep::LineTo(tip.0 - ux * (l * 1.35), tip.1 - uy * (l * 1.35)),
            ]);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(steps)),
                trim_in: l * 1.35,
            })
        }
        // 42: Double perpendicular bar (`||`) at tip.
        42 => {
            let a1 = pt(0.0, hw * 1.1);
            let a2 = pt(0.0, -hw * 1.1);
            let b1 = pt(l * 0.35, hw * 1.1);
            let b2 = pt(l * 0.35, -hw * 1.1);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(a1.0, a1.1),
                    PathStep::LineTo(a2.0, a2.1),
                    PathStep::MoveTo(b1.0, b1.1),
                    PathStep::LineTo(b2.0, b2.1),
                ])),
                trim_in: sw * 0.5,
            })
        }
        // 43: Filled bowtie / hourglass.
        43 => {
            let p0 = pt(0.0, hw);
            let p1 = pt(0.0, -hw);
            let mid = pt(l * 0.55, 0.0);
            let q0 = pt(l * 1.1, hw);
            let q1 = pt(l * 1.1, -hw);
            Some(ArrowGeometry {
                fill: Some(filled_path(vec![
                    PathStep::MoveTo(p0.0, p0.1),
                    PathStep::LineTo(p1.0, p1.1),
                    PathStep::LineTo(mid.0, mid.1),
                    PathStep::Close,
                    PathStep::MoveTo(mid.0, mid.1),
                    PathStep::LineTo(q0.0, q0.1),
                    PathStep::LineTo(q1.0, q1.1),
                    PathStep::Close,
                ])),
                stroke: None,
                trim_in: l * 1.0,
            })
        }
        // 44: Hollow bowtie / hourglass.
        44 => {
            let p0 = pt(0.0, hw);
            let p1 = pt(0.0, -hw);
            let mid = pt(l * 0.55, 0.0);
            let q0 = pt(l * 1.1, hw);
            let q1 = pt(l * 1.1, -hw);
            Some(ArrowGeometry {
                fill: None,
                stroke: Some(stroked_path(vec![
                    PathStep::MoveTo(p0.0, p0.1),
                    PathStep::LineTo(p1.0, p1.1),
                    PathStep::LineTo(mid.0, mid.1),
                    PathStep::Close,
                    PathStep::MoveTo(mid.0, mid.1),
                    PathStep::LineTo(q0.0, q0.1),
                    PathStep::LineTo(q1.0, q1.1),
                    PathStep::Close,
                ])),
                trim_in: l * 1.1,
            })
        }
        // 45: Bullseye (hollow outer circle + filled inner dot).
        45 => {
            let r_out = hw * 0.95;
            let r_in = hw * 0.42;
            let c = pt(r_out, 0.0);
            Some(ArrowGeometry {
                fill: Some(filled_path(circle_steps(c, r_in))),
                stroke: Some(stroked_path(circle_steps(c, r_out))),
                trim_in: 2.0 * r_out,
            })
        }
        // Any out-of-range non-zero ID falls back cleanly to style 4 filled triangle.
        _ => Some(ArrowGeometry {
            fill: Some(filled_path(tri_steps(0.0, l, hw))),
            stroke: None,
            trim_in: l * 0.85,
        }),
    }
}

/// Trims `trim_start` from the beginning and `trim_end` from the end of an open polyline.
pub fn trim_polyline(pts: &[(f64, f64)], trim_start: f64, trim_end: f64) -> Vec<(f64, f64)> {
    if pts.len() < 2 {
        return pts.to_vec();
    }
    let mut out = pts.to_vec();
    if trim_start.is_finite() && trim_start > 1e-9 {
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
    if trim_end.is_finite() && trim_end > 1e-9 {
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

/// Extracts start `(tip, outward_dir)` and end `(tip, outward_dir)` for an open path
/// containing `MoveTo`, `LineTo`, and/or `CubicTo` steps.
pub fn open_path_endpoints(steps: &[PathStep]) -> Option<((f64, f64), (f64, f64), (f64, f64), (f64, f64))> {
    if steps.len() < 2 || steps.iter().any(|s| matches!(s, PathStep::Close)) {
        return None;
    }
    let PathStep::MoveTo(sx, sy) = steps[0] else {
        return None;
    };
    let start_tip = (sx, sy);

    // Find first non-degenerate outgoing tangent from `start_tip`.
    let mut start_dir = (0.0, 0.0);
    let mut cur = start_tip;
    for &st in &steps[1..] {
        match st {
            PathStep::MoveTo(..) | PathStep::Close => return None,
            PathStep::LineTo(x, y) => {
                let d = (cur.0 - x, cur.1 - y);
                if d.0.hypot(d.1) > 1e-9 {
                    start_dir = d;
                    break;
                }
                cur = (x, y);
            }
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                let candidates = [
                    (cur.0 - x1, cur.1 - y1),
                    (cur.0 - x2, cur.1 - y2),
                    (cur.0 - x3, cur.1 - y3),
                ];
                if let Some(&d) = candidates.iter().find(|d| d.0.hypot(d.1) > 1e-9) {
                    start_dir = d;
                    break;
                }
                cur = (x3, y3);
            }
        }
    }

    // Walk to end tip and capture last non-degenerate incoming tangent.
    let mut end_tip = start_tip;
    let mut end_dir = (0.0, 0.0);
    let mut prev = start_tip;
    for &st in &steps[1..] {
        match st {
            PathStep::MoveTo(..) | PathStep::Close => return None,
            PathStep::LineTo(x, y) => {
                let d = (x - prev.0, y - prev.1);
                if d.0.hypot(d.1) > 1e-9 {
                    end_dir = d;
                }
                prev = (x, y);
                end_tip = prev;
            }
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                let candidates = [
                    (x3 - x2, y3 - y2),
                    (x3 - x1, y3 - y1),
                    (x3 - prev.0, y3 - prev.1),
                ];
                if let Some(&d) = candidates.iter().find(|d| d.0.hypot(d.1) > 1e-9) {
                    end_dir = d;
                }
                prev = (x3, y3);
                end_tip = prev;
            }
        }
    }

    if start_dir.0.hypot(start_dir.1) < 1e-9 || end_dir.0.hypot(end_dir.1) < 1e-9 {
        return None;
    }
    Some((start_tip, start_dir, end_tip, end_dir))
}

/// Trims an open path of `MoveTo` + `LineTo`/`CubicTo` steps from start and end
/// by `trim_start` and `trim_end` (in path units), splitting cubics with de Casteljau.
pub fn trim_open_steps(steps: &[PathStep], trim_start: f64, trim_end: f64) -> Vec<PathStep> {
    if steps.len() < 2 || steps.iter().any(|s| matches!(s, PathStep::Close)) {
        return steps.to_vec();
    }
    let PathStep::MoveTo(sx, sy) = steps[0] else {
        return steps.to_vec();
    };
    #[derive(Clone, Copy)]
    enum Seg {
        Line((f64, f64), (f64, f64)),
        Cubic((f64, f64), (f64, f64), (f64, f64), (f64, f64)),
    }
    let mut segs: Vec<Seg> = Vec::with_capacity(steps.len() - 1);
    let mut cur = (sx, sy);
    for &st in &steps[1..] {
        match st {
            PathStep::LineTo(x, y) => {
                segs.push(Seg::Line(cur, (x, y)));
                cur = (x, y);
            }
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                segs.push(Seg::Cubic(cur, (x1, y1), (x2, y2), (x3, y3)));
                cur = (x3, y3);
            }
            PathStep::MoveTo(..) | PathStep::Close => return steps.to_vec(),
        }
    }

    let cubic_approx_len = |p0: (f64, f64), p1: (f64, f64), p2: (f64, f64), p3: (f64, f64)| -> f64 {
        let chord = (p3.0 - p0.0).hypot(p3.1 - p0.1);
        let poly = (p1.0 - p0.0).hypot(p1.1 - p0.1)
            + (p2.0 - p1.0).hypot(p2.1 - p1.1)
            + (p3.0 - p2.0).hypot(p3.1 - p2.1);
        0.5 * (chord + poly)
    };

    let split_cubic = |p0: (f64, f64), p1: (f64, f64), p2: (f64, f64), p3: (f64, f64), t: f64| {
        let lerp = |a: (f64, f64), b: (f64, f64)| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        let q0 = lerp(p0, p1);
        let q1 = lerp(p1, p2);
        let q2 = lerp(p2, p3);
        let r0 = lerp(q0, q1);
        let r1 = lerp(q1, q2);
        let s = lerp(r0, r1);
        ((p0, q0, r0, s), (s, r1, q2, p3))
    };

    // Trim from start.
    if trim_start.is_finite() && trim_start > 1e-9 {
        let mut rem = trim_start;
        while !segs.is_empty() && rem > 1e-9 {
            match segs[0] {
                Seg::Line(a, b) => {
                    let d = (b.0 - a.0).hypot(b.1 - a.1);
                    if d > rem + 1e-9 {
                        let t = rem / d;
                        segs[0] = Seg::Line((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t), b);
                        break;
                    }
                    rem -= d;
                    segs.remove(0);
                }
                Seg::Cubic(p0, p1, p2, p3) => {
                    let d = cubic_approx_len(p0, p1, p2, p3);
                    if d > rem + 1e-9 {
                        let t = (rem / d).clamp(0.0, 0.999);
                        let (_, right) = split_cubic(p0, p1, p2, p3, t);
                        segs[0] = Seg::Cubic(right.0, right.1, right.2, right.3);
                        break;
                    }
                    rem -= d;
                    segs.remove(0);
                }
            }
        }
    }

    // Trim from end.
    if trim_end.is_finite() && trim_end > 1e-9 {
        let mut rem = trim_end;
        while !segs.is_empty() && rem > 1e-9 {
            let last_idx = segs.len() - 1;
            match segs[last_idx] {
                Seg::Line(a, b) => {
                    let d = (b.0 - a.0).hypot(b.1 - a.1);
                    if d > rem + 1e-9 {
                        let t = 1.0 - rem / d;
                        segs[last_idx] = Seg::Line(a, (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
                        break;
                    }
                    rem -= d;
                    segs.pop();
                }
                Seg::Cubic(p0, p1, p2, p3) => {
                    let d = cubic_approx_len(p0, p1, p2, p3);
                    if d > rem + 1e-9 {
                        let t = (1.0 - rem / d).clamp(0.001, 1.0);
                        let (left, _) = split_cubic(p0, p1, p2, p3, t);
                        segs[last_idx] = Seg::Cubic(left.0, left.1, left.2, left.3);
                        break;
                    }
                    rem -= d;
                    segs.pop();
                }
            }
        }
    }

    if segs.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(segs.len() + 1);
    let first_pt = match segs[0] {
        Seg::Line(a, _) | Seg::Cubic(a, ..) => a,
    };
    out.push(PathStep::MoveTo(first_pt.0, first_pt.1));
    for seg in segs {
        match seg {
            Seg::Line(_, b) => out.push(PathStep::LineTo(b.0, b.1)),
            Seg::Cubic(_, p1, p2, p3) => out.push(PathStep::CubicTo(p1.0, p1.1, p2.0, p2.1, p3.0, p3.1)),
        }
    }
    out
}

// ── Complete Visio 24-entry line dash pattern table (0..=23) ─────────────────

/// Unitless dash/gap multipliers (scaled by `width_pt.max(0.75)`) for Visio
/// `LinePattern` indices `0..=23`.
///
/// - `0`: None (no stroke)
/// - `1`: Solid (continuous line, empty slice)
/// - `2..=23`: Standard Visio dash, dot, dash-dot, long-dash, double-dash, and chain patterns
pub const VISIO_DASH_TABLE: [&[f64]; VISIO_LINE_PATTERN_COUNT] = [
    &[],                                      // 0: None (no line)
    &[],                                      // 1: Solid
    &[4.0, 2.0],                              // 2: Dash
    &[1.0, 2.0],                              // 3: Dot
    &[4.0, 2.0, 1.0, 2.0],                    // 4: Dash-Dot
    &[4.0, 2.0, 1.0, 2.0, 1.0, 2.0],          // 5: Dash-Dot-Dot
    &[2.0, 2.0],                              // 6: Short Dash
    &[8.0, 2.0],                              // 7: Long Dash
    &[8.0, 2.0, 2.0, 2.0],                    // 8: Long Dash - Short Dash
    &[8.0, 2.0, 1.0, 2.0],                    // 9: Long Dash - Dot
    &[0.75, 1.25],                            // 10: Dense Dot
    &[6.0, 4.0],                              // 11: Wide Dash
    &[1.0, 4.0],                              // 12: Wide Dot
    &[4.0, 5.0],                              // 13: Dash - Long Gap
    &[8.0, 2.0, 1.0, 2.0, 1.0, 2.0],          // 14: Long Dash - Dot - Dot
    &[12.0, 3.0],                             // 15: Extra Long Dash
    &[12.0, 3.0, 4.0, 3.0],                   // 16: Extra Long Dash - Dash
    &[12.0, 2.0, 1.0, 2.0, 1.0, 2.0],         // 17: Extra Long Dash - Dot - Dot
    &[2.0, 1.5, 2.0, 4.0],                    // 18: Double Short Dash - Long Gap
    &[4.0, 2.0, 1.0, 1.5, 1.0, 1.5, 1.0, 2.0], // 19: Dash - Triple Dot
    &[4.0, 1.5, 4.0, 2.0, 1.0, 1.5, 1.0, 2.0], // 20: Double Dash - Double Dot
    &[3.0, 1.0],                              // 21: Medium Dash - Tight Gap
    &[8.0, 2.0, 2.0, 1.5, 2.0, 2.0],          // 22: Long Dash - Double Short Dash
    &[2.0, 1.5, 0.75, 1.5],                   // 23: Fine Dash - Fine Dot
];

/// Returns `true` when Visio `LinePattern` `pattern_id` means "no line" (`0`).
#[inline]
pub fn is_visio_line_none(pattern_id: u8) -> bool {
    pattern_id == 0
}

/// Human-readable name for Visio `LinePattern` `0..=23`.
pub fn visio_dash_name(pattern_id: u8) -> &'static str {
    match pattern_id {
        0 => "None",
        1 => "Solid",
        2 => "Dash",
        3 => "Dot",
        4 => "Dash-Dot",
        5 => "Dash-Dot-Dot",
        6 => "Short Dash",
        7 => "Long Dash",
        8 => "Long Dash Short Dash",
        9 => "Long Dash Dot",
        10 => "Dense Dot",
        11 => "Wide Dash",
        12 => "Wide Dot",
        13 => "Dash Long Gap",
        14 => "Long Dash Dot Dot",
        15 => "Extra Long Dash",
        16 => "Extra Long Dash Dash",
        17 => "Extra Long Dash Dot Dot",
        18 => "Double Short Dash",
        19 => "Dash Triple Dot",
        20 => "Double Dash Double Dot",
        21 => "Medium Dash Tight Gap",
        22 => "Long Dash Double Short Dash",
        23 => "Fine Dash Fine Dot",
        _ => "Solid",
    }
}

/// Computes concrete dash/gap lengths in points for Visio `LinePattern` `0..=23`,
/// scaled proportionally with `width_pt` (clamped to a minimum `0.75 pt` scale basis).
///
/// Returns `None` for `0` (no line), `1` (solid), or out-of-range IDs.
pub fn visio_dash_lengths_pt(pattern_id: u8, width_pt: f64) -> Option<Vec<f64>> {
    let raw = VISIO_DASH_TABLE.get(pattern_id as usize).copied()?;
    if raw.is_empty() {
        return None;
    }
    let w = if width_pt.is_finite() { width_pt.max(0.75) } else { 0.75 };
    Some(raw.iter().map(|&m| m * w).collect())
}

/// Maps Visio `LinePattern` `0..=23` into a [`DashPattern`] suitable for [`crate::model::Stroke::dash`].
///
/// Standard patterns (`1..=5`, `7`) map to named variants; patterns `6`, `8..=23`
/// produce `DashPattern::Custom` scaled against `width_pt` (defaulting to `1.0 pt` when omitted).
pub fn visio_dash_pattern(pattern_id: u8, width_pt: f64) -> DashPattern {
    match pattern_id {
        0 | 1 => DashPattern::Solid,
        2 => DashPattern::Dash,
        3 => DashPattern::Dot,
        4 => DashPattern::DashDot,
        5 => DashPattern::DashDotDot,
        7 => DashPattern::LongDash,
        6 | 8..=23 => match visio_dash_lengths_pt(pattern_id, width_pt) {
            Some(lens) => DashPattern::Custom(lens, 0.0),
            None => DashPattern::Solid,
        },
        _ => DashPattern::Solid,
    }
}

/// Computes arrowhead length in inches from Visio `size_id` and `stroke_w_in`, rejecting non-finite widths/lengths.
#[inline]
pub fn arrow_head_length(size_id: u8, stroke_w_in: f64) -> Option<f64> {
    if !stroke_w_in.is_finite() {
        return None;
    }
    let sw = stroke_w_in.max(1.0 / 72.0);
    let base = (sw * 6.5).max(0.08);
    let l = base * arrow_size_scale(size_id);
    if l.is_finite() { Some(l) } else { None }
}

/// Whether `style_id` is an explicit Visio arrowhead style (`1..=MAX_ARROW_STYLE`).
#[inline]
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
pub(crate) const fn is_valid_arrow_style(style_id: u8) -> bool {
    style_id >= 1 && style_id <= MAX_ARROW_STYLE
}

#[cfg(test)]
mod w21_tests {
    use super::*;

    #[test]
    fn arrow_length_and_style_bounds() {
        assert_eq!(arrow_head_length(2, f64::NAN), None);
        assert_eq!(arrow_head_length(2, f64::MAX), None);
        assert!(arrow_head_length(0, 0.0).unwrap() >= 0.08 * 0.65);
        assert!(build_arrow(4, 2, (0.0, 0.0), (1.0, 0.0), f64::MAX).is_none());
        assert!(is_valid_arrow_style(1));
        assert!(is_valid_arrow_style(MAX_ARROW_STYLE));
        assert!(!is_valid_arrow_style(0));
        assert!(!is_valid_arrow_style(MAX_ARROW_STYLE + 1));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_arrow_size_scale_bounds() {
        let size_id: u8 = kani::any();
        let s = arrow_size_scale(size_id);
        assert!(s.is_finite());
        assert!(s >= 0.65 && s <= 2.75);
    }

    #[kani::proof]
    fn verify_arrow_head_length_finite() {
        let size_id: u8 = kani::any();
        let stroke_w_in: f64 = kani::any();
        match arrow_head_length(size_id, stroke_w_in) {
            None => {}
            Some(l) => {
                assert!(stroke_w_in.is_finite());
                assert!(l.is_finite());
                assert!(l >= 0.05);
            }
        }
    }

    #[kani::proof]
    fn verify_is_valid_arrow_style_and_line_none() {
        let style_id: u8 = kani::any();
        let pattern_id: u8 = kani::any();
        assert_eq!(is_valid_arrow_style(style_id), style_id >= 1 && style_id <= MAX_ARROW_STYLE);
        assert_eq!(is_visio_line_none(pattern_id), pattern_id == 0);
    }
}
