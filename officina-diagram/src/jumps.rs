//! Connector line-jump (bridge) resolution (`docs/spec/officina-diagram.md` §4.3, §5.3, D2).
//!
//! Computes bridge intersections between orthogonal/straight connector polylines
//! with hard ceilings `MAX_JUMPS_PER_CONNECTOR` and `MAX_JUMPS_PER_PAGE`.

use crate::model::{MAX_JUMPS_PER_CONNECTOR, MAX_JUMPS_PER_PAGE};

/// Which crossing lines receive a jump (`PageLineJumpCode` / `ShapePermeable*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum JumpCode {
    #[default]
    None = 0,
    Horizontal = 1,
    Vertical = 2,
    LastRouted = 3,
    DisplayOrder = 4,
}

impl JumpCode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Horizontal,
            2 => Self::Vertical,
            3 => Self::LastRouted,
            4 => Self::DisplayOrder,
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

/// A single jump crossing along connector `connector_idx`, segment `seg_idx`, at parameter `t ∈ (0, 1)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineJump {
    pub connector_idx: usize,
    pub seg_idx: usize,
    pub t: f64,
    pub x: f64,
    pub y: f64,
}

/// Finds bounded line-jump crossings across connector polylines (ordered back-to-front).
/// Respects `MAX_JUMPS_PER_CONNECTOR` and `MAX_JUMPS_PER_PAGE`.
pub fn find_line_jumps(polylines: &[&[(f64, f64)]], opts: &JumpOptions) -> Vec<LineJump> {
    if opts.code == JumpCode::None || polylines.len() < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut per_conn = vec![0usize; polylines.len()];

    for i in 0..polylines.len() {
        for j in (i + 1)..polylines.len() {
            if out.len() >= MAX_JUMPS_PER_PAGE {
                return out;
            }
            let a = polylines[i];
            let b = polylines[j];
            for (sa, wa) in a.windows(2).enumerate() {
                for (sb, wb) in b.windows(2).enumerate() {
                    if out.len() >= MAX_JUMPS_PER_PAGE {
                        return out;
                    }
                    let Some((ta, tb, ix, iy)) = proper_intersection(wa[0], wa[1], wb[0], wb[1]) else {
                        continue;
                    };
                    let target = match opts.code {
                        JumpCode::None => continue,
                        JumpCode::Horizontal => {
                            let a_horiz = (wa[1].0 - wa[0].0).abs() >= (wa[1].1 - wa[0].1).abs();
                            if a_horiz { (i, sa, ta) } else { (j, sb, tb) }
                        }
                        JumpCode::Vertical => {
                            let a_vert = (wa[1].1 - wa[0].1).abs() >= (wa[1].0 - wa[0].0).abs();
                            if a_vert { (i, sa, ta) } else { (j, sb, tb) }
                        }
                        JumpCode::LastRouted | JumpCode::DisplayOrder => (j, sb, tb),
                    };
                    if per_conn[target.0] >= MAX_JUMPS_PER_CONNECTOR {
                        continue;
                    }
                    per_conn[target.0] += 1;
                    out.push(LineJump {
                        connector_idx: target.0,
                        seg_idx: target.1,
                        t: target.2,
                        x: ix,
                        y: iy,
                    });
                }
            }
        }
    }
    out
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
