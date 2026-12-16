//! Outlines of OOXML's preset shapes (ECMA-376 Part 1 §20.1.10.56) as paths
//! in a shape's own box: from the standard's definitions (`presets`), with
//! hand-made ones for the most used as a fallback. A name neither knows
//! draws as its box and is kept by name, so a round trip keeps it.

use crate::{Geom, Path, PathCmd};

/// Bézier handle length for a quarter circle, as a fraction of the radius.
const K: f64 = 0.552_284_75;

#[inline]
pub(crate) fn scaled_adj(base: i64, val: i64, lo: i64, hi: i64, denom: i64) -> i64 {
    if denom == 0 || lo > hi {
        return 0;
    }
    let scaled = (base as i128 * val.clamp(lo, hi) as i128) / denom as i128;
    scaled.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

#[inline]
pub(crate) fn clamped_adj_hi(num: i64, w: i64, ss: i64) -> i64 {
    let hi = (num as i128 * w.max(0) as i128) / ss.max(1) as i128;
    hi.clamp(0, i64::MAX as i128) as i64
}

fn adj(geom_adj: &[(std::sync::Arc<str>, i64)], name: &str, default: i64) -> i64 {
    geom_adj.iter().find(|(n, _)| &**n == name).map_or(default, |(_, v)| *v)
}

fn poly(w: i64, h: i64, pts: &[(i64, i64)]) -> Path {
    let mut cmds = Vec::with_capacity(pts.len() + 1);
    for (i, &(x, y)) in pts.iter().enumerate() {
        cmds.push(if i == 0 { PathCmd::Move(x, y) } else { PathCmd::Line(x, y) });
    }
    cmds.push(PathCmd::Close);
    Path { w, h, cmds, filled: true, stroked: true }
}

/// An ellipse arc's quarter from angle `a0` to `a0 + 90°` (`a0` a multiple of 90).
fn quarter(cmds: &mut Vec<PathCmd>, cx: i64, cy: i64, rx: i64, ry: i64, q: u8) {
    let (kx, ky) = ((rx as f64 * K) as i64, (ry as f64 * K) as i64);
    // Clockwise in screen coordinates: right → bottom → left → top → right.
    let c = match q % 4 {
        0 => PathCmd::Cubic(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry),
        1 => PathCmd::Cubic(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy),
        2 => PathCmd::Cubic(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry),
        _ => PathCmd::Cubic(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy),
    };
    cmds.push(c);
}

/// Where a geometry's text goes in a `w` × `h` box: left, top, right,
/// bottom (a preset's own text rectangle, else the whole box).
pub fn text_rect(g: &Geom, w: i64, h: i64) -> [i64; 4] {
    match g {
        Geom::Preset { name, adj } => crate::presets::preset(name).map_or([0, 0, w, h], |d| d.text_rect(w, h, adj)),
        Geom::Custom(_) => [0, 0, w, h],
    }
}

/// The paths of a geometry in a `w` × `h` box, and whether it was drawn as
/// itself (`false`: an unknown preset drawn as its box).
pub fn paths(g: &Geom, w: i64, h: i64) -> (Vec<Path>, bool) {
    let (name, a) = match g {
        Geom::Custom(p) => return (p.clone(), true),
        Geom::Preset { name, adj } => (&**name, adj.as_slice()),
    };
    // The standard's own definition, when it has one.
    if let Some(d) = crate::presets::preset(name) {
        return (d.paths(w, h, a), true);
    }
    let ss = w.min(h);
    let p = match name {
        "rect" => poly(w, h, &[(0, 0), (w, 0), (w, h), (0, h)]),
        "roundRect" => {
            let r = scaled_adj(ss, adj(a, "adj", 16_667), 0, 50_000, 100_000);
            Path { w, h, cmds: round_rect(w, h, r), filled: true, stroked: true }
        }
        "ellipse" => {
            let (cx, cy, rx, ry) = (w / 2, h / 2, w / 2, h / 2);
            let mut c = vec![PathCmd::Move(cx + rx, cy)];
            for q in 0..4 {
                quarter(&mut c, cx, cy, rx, ry, q);
            }
            c.push(PathCmd::Close);
            Path { w, h, cmds: c, filled: true, stroked: true }
        }
        "triangle" => {
            let x = scaled_adj(w, adj(a, "adj", 50_000), 0, 100_000, 100_000);
            poly(w, h, &[(x, 0), (w, h), (0, h)])
        }
        "rtTriangle" => poly(w, h, &[(0, 0), (w, h), (0, h)]),
        "diamond" => poly(w, h, &[(w / 2, 0), (w, h / 2), (w / 2, h), (0, h / 2)]),
        "parallelogram" => {
            let hi = clamped_adj_hi(100_000, w, ss);
            let x = scaled_adj(ss, adj(a, "adj", 25_000), 0, hi, 100_000);
            poly(w, h, &[(x, 0), (w, 0), (w - x, h), (0, h)])
        }
        "trapezoid" => {
            let hi = clamped_adj_hi(50_000, w, ss);
            let x = scaled_adj(ss, adj(a, "adj", 25_000), 0, hi, 100_000);
            poly(w, h, &[(x, 0), (w - x, 0), (w, h), (0, h)])
        }
        "pentagon" => regular(w, h, 5),
        "hexagon" => {
            let hi = clamped_adj_hi(50_000, w, ss);
            let x = scaled_adj(ss, adj(a, "adj", 25_000), 0, hi, 100_000);
            poly(w, h, &[(x, 0), (w - x, 0), (w, h / 2), (w - x, h), (x, h), (0, h / 2)])
        }
        "octagon" => {
            let x = scaled_adj(ss, adj(a, "adj", 29_289), 0, 50_000, 100_000);
            poly(w, h, &[(x, 0), (w - x, 0), (w, x), (w, h - x), (w - x, h), (x, h), (0, h - x), (0, x)])
        }
        "star5" => star(w, h, 5, 0.381_966),
        "plus" => {
            let x = scaled_adj(ss, adj(a, "adj", 25_000), 0, 50_000, 100_000);
            poly(w, h, &[(x, 0), (w - x, 0), (w - x, x), (w, x), (w, h - x), (w - x, h - x), (w - x, h), (x, h), (x, h - x), (0, h - x), (0, x), (x, x)])
        }
        "rightArrow" | "leftArrow" | "upArrow" | "downArrow" => {
            let body = adj(a, "adj1", 50_000).clamp(0, 100_000);
            let head = adj(a, "adj2", 50_000).clamp(0, 100_000);
            // Drawn pointing right in a (len × thick) box, then turned.
            let (len, thick) = if matches!(name, "rightArrow" | "leftArrow") { (w, h) } else { (h, w) };
            let hl = scaled_adj(ss, head, 0, 100_000, 100_000).min(len);
            let t0 = scaled_adj(thick, 100_000 - body, 0, 100_000, 200_000);
            let t1 = thick - t0;
            let pts = [(0, t0), (len - hl, t0), (len - hl, 0), (len, thick / 2), (len - hl, thick), (len - hl, t1), (0, t1)];
            let pts: Vec<(i64, i64)> = match name {
                "rightArrow" => pts.to_vec(),
                "leftArrow" => pts.iter().map(|&(x, y)| (len - x, y)).collect(),
                "downArrow" => pts.iter().map(|&(x, y)| (y, x)).collect(),
                _ => pts.iter().map(|&(x, y)| (y, len - x)).collect(),
            };
            poly(w, h, &pts)
        }
        "chevron" | "homePlate" => {
            let hi = clamped_adj_hi(100_000, w, ss);
            let x = scaled_adj(ss, adj(a, "adj", 50_000), 0, hi, 100_000);
            if name == "chevron" {
                poly(w, h, &[(0, 0), (w - x, 0), (w, h / 2), (w - x, h), (0, h), (x, h / 2)])
            } else {
                poly(w, h, &[(0, 0), (w - x, 0), (w, h / 2), (w - x, h), (0, h)])
            }
        }
        "line" | "straightConnector1" => Path { w, h, cmds: vec![PathCmd::Move(0, 0), PathCmd::Line(w, h)], filled: false, stroked: true },
        _ => return (vec![poly(w, h, &[(0, 0), (w, 0), (w, h), (0, h)])], false),
    };
    (vec![p], true)
}

/// A rectangle with corners of radius `r`, clockwise from the top edge.
fn round_rect(w: i64, h: i64, r: i64) -> Vec<PathCmd> {
    let k = (r as f64 * K) as i64;
    vec![
        PathCmd::Move(r, 0),
        PathCmd::Line(w - r, 0),
        PathCmd::Cubic(w - r + k, 0, w, r - k, w, r),
        PathCmd::Line(w, h - r),
        PathCmd::Cubic(w, h - r + k, w - r + k, h, w - r, h),
        PathCmd::Line(r, h),
        PathCmd::Cubic(r - k, h, 0, h - r + k, 0, h - r),
        PathCmd::Line(0, r),
        PathCmd::Cubic(0, r - k, r - k, 0, r, 0),
        PathCmd::Close,
    ]
}

fn regular(w: i64, h: i64, n: usize) -> Path {
    let pts: Vec<(i64, i64)> = (0..n)
        .map(|i| {
            let t = -std::f64::consts::FRAC_PI_2 + i as f64 * std::f64::consts::TAU / n as f64;
            ((w as f64 / 2.0 * (1.0 + t.cos())) as i64, (h as f64 / 2.0 * (1.0 + t.sin())) as i64)
        })
        .collect();
    poly(w, h, &pts)
}

fn star(w: i64, h: i64, n: usize, inner: f64) -> Path {
    let pts: Vec<(i64, i64)> = (0..2 * n)
        .map(|i| {
            let r = if i % 2 == 0 { 1.0 } else { inner };
            let t = -std::f64::consts::FRAC_PI_2 + i as f64 * std::f64::consts::PI / n as f64;
            ((w as f64 / 2.0 * (1.0 + r * t.cos())) as i64, (h as f64 / 2.0 * (1.0 + r * t.sin())) as i64)
        })
        .collect();
    poly(w, h, &pts)
}

/// A geometry's adjust handles in a `w` × `h` box (none for a custom one
/// or a preset the standard doesn't define).
pub fn handles(g: &Geom, w: i64, h: i64) -> Vec<(i64, i64)> {
    match g {
        Geom::Preset { name, adj } => crate::presets::preset(name).map_or_else(Vec::new, |d| d.handles(w, h, adj)),
        Geom::Custom(_) => Vec::new(),
    }
}

/// The geometry after handle `i` is dragged to (`tx`, `ty`) in a `w` × `h`
/// box; `None` when it has no such handle.
pub fn drag_handle(g: &Geom, i: usize, w: i64, h: i64, tx: i64, ty: i64) -> Option<Geom> {
    let Geom::Preset { name, adj } = g else { return None };
    let d = crate::presets::preset(name)?;
    if i >= d.handles(w, h, adj).len() {
        return None;
    }
    Some(Geom::Preset { name: name.clone(), adj: d.drag_handle(i, w, h, adj, tx, ty) })
}

#[cfg(test)]
mod w18_tests {
    use super::*;

    #[test]
    fn large_dimensions_scale_without_overflow() {
        let s = scaled_adj(i64::MAX, 50_000, 0, 100_000, 100_000);
        assert_eq!(s, i64::MAX / 2);
        assert_eq!(scaled_adj(100, 50, 0, 100, 0), 0);
        assert_eq!(scaled_adj(100, 50, 100, 0, 100), 0);
        assert_eq!(clamped_adj_hi(100_000, i64::MAX, 10), i64::MAX);
        assert_eq!(clamped_adj_hi(50_000, -100, 0), 0);
    }

    #[test]
    fn nonfinite_preset_coords_clamp_to_zero() {
        assert_eq!(crate::presets::clamp_coord(f64::NAN), 0);
        assert_eq!(crate::presets::clamp_coord(f64::INFINITY), 0);
        assert_eq!(crate::presets::clamp_coord(f64::NEG_INFINITY), 0);
        assert_eq!(crate::presets::clamp_coord(1e20), 1_000_000_000_000);
        assert_eq!(crate::presets::clamp_coord(-1e20), -1_000_000_000_000);
    }

    #[test]
    fn builder_and_custom_paths_exercise_eval_and_arc_under_miri() {
        let g = Geom::Custom(vec![poly(100, 50, &[(0, 0), (100, 0), (100, 50)])]);
        let (p, known) = paths(&g, 100, 50);
        assert!(known && p.len() == 1);
        assert_eq!(text_rect(&g, 100, 50), [0, 0, 100, 50]);

        let mut b = crate::presets::Builder::new();
        b.path(100.0, 100.0, true, true);
        let x = b.arg("50");
        let y = b.arg("0");
        b.cmd(crate::presets::Cmd::Move(x, y));
        let r = b.arg("50");
        let nan_expr = b.formula("*/ 1 0 0").unwrap();
        let _ = nan_expr;
        b.cmd(crate::presets::Cmd::Arc(r, r, x, x));
        b.rect("0", "0", "100", "100");
        let def = b.finish();
        assert_eq!(def.text_rect(100, 100, &[]), [0, 0, 100, 100]);
        let ps = def.paths(100, 100, &[]);
        assert_eq!(ps.len(), 1);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn scaled_adj_bounded_no_overflow() {
        let base: i64 = kani::any();
        let val: i64 = kani::any();
        let lo: i64 = kani::any();
        let hi: i64 = kani::any();
        let denom: i64 = kani::any();
        let res = scaled_adj(base, val, lo, hi, denom);
        if denom == 0 || lo > hi {
            assert_eq!(res, 0);
        }
    }

    #[kani::proof]
    fn clamped_adj_hi_non_negative_no_overflow() {
        let num: i64 = kani::any();
        let w: i64 = kani::any();
        let ss: i64 = kani::any();
        kani::assume(num >= 0 && num <= 200_000);
        let hi = clamped_adj_hi(num, w, ss);
        assert!(hi >= 0);
    }

    #[kani::proof]
    fn clamp_coord_bounded_for_all_f64() {
        let x: f64 = kani::any();
        let c = crate::presets::clamp_coord(x);
        if !x.is_finite() {
            assert_eq!(c, 0);
        } else {
            assert!((-1_000_000_000_000..=1_000_000_000_000).contains(&c));
        }
    }
}
