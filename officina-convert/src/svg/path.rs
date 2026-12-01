//! Clean-room SVG path `d` grammar, 2D affine transforms, points lists,
//! lengths, and CSS/SVG color parsers shared by `svg::read` and `odg::read`.
//!
//! Zero `unsafe`, zero `.unwrap()`/`.expect()`, strict `NaN`/`Inf` and
//! huge-coordinate rejection, and hard command/point ceilings.

use std::f64::consts::{FRAC_PI_2, PI, TAU};

use officina_diagram::geom::{apply, mul, Affine2D, IDENTITY};
use officina_diagram::model::{rgba, Rgba};
use officina_diagram::units::{MM_PER_IN, PT_PER_IN};

/// Hard coordinate ceiling in user units / inches to prevent float overflow or `.odiagram` poisoning.
pub(crate) const MAX_COORD: f64 = 1e7;
/// Maximum number of transform functions in a single `transform="..."` attribute.
const MAX_TRANSFORMS: usize = 64;

/// A lowered SVG path command in SVG user coordinates (Y-down).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SvgCmd {
    MoveTo(f64, f64),
    LineTo(f64, f64),
    CubicTo(f64, f64, f64, f64, f64, f64),
    Close,
}

#[inline]
pub(crate) fn check_coord(v: f64, what: &str) -> Result<f64, String> {
    if !v.is_finite() || v.abs() > MAX_COORD {
        return Err(format!("non-finite or out-of-range {what}"));
    }
    Ok(v)
}

#[inline]
pub(crate) fn check_finite(v: f64, what: &str) -> Result<f64, String> {
    if !v.is_finite() {
        return Err(format!("non-finite {what}"));
    }
    Ok(v)
}

/// Parses a finite floating-point number strictly (rejecting `NaN`, `Inf`, and `|v| > MAX_COORD`).
pub(crate) fn parse_coord(s: &str, what: &str) -> Result<f64, String> {
    let v = s
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("invalid {what}"))?;
    check_coord(v, what)
}

/// Parses an SVG/CSS length into inches, using `user_unit_in` for unitless numbers (`px` = `1/96 in`).
/// Rejects `NaN`, `Inf`, and out-of-range values. Returns `Ok(None)` for percentage strings if not handled.
pub(crate) fn parse_length_in(s: &str, user_unit_in: f64) -> Result<Option<f64>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let split = s
        .find(|c: char| c.is_ascii_alphabetic() || c == '%')
        .unwrap_or(s.len());
    let num_str = s[..split].trim();
    let unit = s[split..].trim().to_ascii_lowercase();
    let v: f64 = num_str
        .parse::<f64>()
        .map_err(|_| format!("invalid length '{s}'"))?;
    check_coord(v, "length")?;
    let factor = match unit.as_str() {
        "" => user_unit_in,
        "px" => 1.0 / 96.0,
        "pt" => 1.0 / PT_PER_IN,
        "pc" => 12.0 / PT_PER_IN,
        "in" => 1.0,
        "cm" => 10.0 / MM_PER_IN,
        "mm" => 1.0 / MM_PER_IN,
        "twip" => 1.0 / 1440.0,
        "%" => return Ok(None),
        _ => return Err(format!("unsupported length unit '{unit}'")),
    };
    let out = v * factor;
    check_coord(out, "length in inches")?;
    Ok(Some(out))
}

/// Parses an SVG/CSS length into user units (given `user_unit_in`), or a percentage relative to `pct_base`.
pub(crate) fn parse_length_user(s: &str, user_unit_in: f64, pct_base: f64) -> Result<f64, String> {
    let s = s.trim();
    if let Some(p) = s.strip_suffix('%') {
        let v = p
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("invalid percent '{s}'"))?;
        check_coord(v, "percent")?;
        return check_coord(pct_base * (v / 100.0), "percent length");
    }
    let split = s
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(s.len());
    let num_str = s[..split].trim();
    let unit = s[split..].trim().to_ascii_lowercase();
    let v: f64 = num_str
        .parse::<f64>()
        .map_err(|_| format!("invalid length '{s}'"))?;
    check_coord(v, "length")?;
    if unit.is_empty() {
        return Ok(v);
    }
    let inches = parse_length_in(s, user_unit_in)?
        .ok_or_else(|| format!("invalid length '{s}'"))?;
    let denom = if user_unit_in.abs() > 1e-12 {
        user_unit_in
    } else {
        1.0 / 96.0
    };
    check_coord(inches / denom, "user length")
}

/// Parses an SVG `points="x1,y1 x2,y2 ..."` attribute.
pub(crate) fn parse_points(s: &str, max_pts: usize) -> Result<Vec<(f64, f64)>, String> {
    let mut cur = NumCursor::new(s);
    let mut pts = Vec::new();
    while let Some(x) = cur.next_number()? {
        let y = cur
            .next_number()?
            .ok_or_else(|| "odd coordinate count in points".to_string())?;
        if pts.len() >= max_pts {
            return Err("too many points in polyline/polygon".into());
        }
        pts.push((check_coord(x, "point x")?, check_coord(y, "point y")?));
    }
    Ok(pts)
}

/// Parses an SVG `transform="..."` attribute into a composed `Affine2D` (`[a, b, c, d, e, f]`).
pub(crate) fn parse_transform(s: &str) -> Result<Affine2D, String> {
    let mut m = IDENTITY;
    let mut rest = s.trim();
    let mut count = 0usize;
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            break;
        }
        count += 1;
        if count > MAX_TRANSFORMS {
            return Err("too many transform operations".into());
        }
        let open = rest
            .find('(')
            .ok_or_else(|| "malformed transform: missing '('".to_string())?;
        let fname = rest[..open].trim().to_ascii_lowercase();
        let after = &rest[open + 1..];
        let close = after
            .find(')')
            .ok_or_else(|| "malformed transform: missing ')'".to_string())?;
        let args_str = &after[..close];
        rest = &after[close + 1..];

        let mut cur = NumCursor::new(args_str);
        let mut args = Vec::new();
        while let Some(n) = cur.next_number()? {
            args.push(check_coord(n, "transform arg")?);
            if args.len() > 6 {
                return Err("too many arguments in transform".into());
            }
        }
        let step: Affine2D = match fname.as_str() {
            "matrix" if args.len() == 6 => [args[0], args[1], args[2], args[3], args[4], args[5]],
            "translate" if args.len() == 1 || args.len() == 2 => {
                let tx = args[0];
                let ty = args.get(1).copied().unwrap_or(0.0);
                [1.0, 0.0, 0.0, 1.0, tx, ty]
            }
            "scale" if args.len() == 1 || args.len() == 2 => {
                let sx = args[0];
                let sy = args.get(1).copied().unwrap_or(sx);
                [sx, 0.0, 0.0, sy, 0.0, 0.0]
            }
            "rotate" if args.len() == 1 || args.len() == 3 => {
                let rad = args[0].to_radians();
                let (sa, ca) = rad.sin_cos();
                let r = [ca, sa, -sa, ca, 0.0, 0.0];
                if args.len() == 3 {
                    let (cx, cy) = (args[1], args[2]);
                    let t1 = [1.0, 0.0, 0.0, 1.0, cx, cy];
                    let t2 = [1.0, 0.0, 0.0, 1.0, -cx, -cy];
                    mul(&t1, &mul(&r, &t2))
                } else {
                    r
                }
            }
            "skewx" if args.len() == 1 => {
                let t = args[0].to_radians().tan();
                check_coord(t, "skewX")?;
                [1.0, 0.0, t, 1.0, 0.0, 0.0]
            }
            "skewy" if args.len() == 1 => {
                let t = args[0].to_radians().tan();
                check_coord(t, "skewY")?;
                [1.0, t, 0.0, 1.0, 0.0, 0.0]
            }
            _ => return Err(format!("unsupported transform '{fname}'")),
        };
        m = mul(&m, &step);
        for v in m {
            check_coord(v, "composed transform")?;
        }
    }
    Ok(m)
}

/// Full clean-room SVG 1.1 path `d` parser supporting `M/m L/l H/h V/v C/c S/s Q/q T/t A/a Z/z`.
/// Lowers quadratics and elliptical arcs cleanly into cubic Bézier curves.
pub(crate) fn parse_path_d(d: &str, max_cmds: usize) -> Result<Vec<SvgCmd>, String> {
    let mut cur = NumCursor::new(d);
    let mut out = Vec::new();
    let mut pen = (0.0f64, 0.0f64);
    let mut sub_start = (0.0f64, 0.0f64);
    let mut last_cubic_ctrl: Option<(f64, f64)> = None;
    let mut last_quad_ctrl: Option<(f64, f64)> = None;
    let mut cmd: Option<u8> = None;

    while !cur.is_eof() {
        cur.skip_ws_comma();
        if cur.is_eof() {
            break;
        }
        let b = cur.peek();
        if let Some(ch) = b.filter(|c| c.is_ascii_alphabetic()) {
            cur.bump();
            cmd = Some(ch);
        } else if cmd.is_none() {
            return Err("SVG path data must start with a command".into());
        }

        let Some(c) = cmd else { break };
        if out.len() >= max_cmds {
            return Err("SVG path exceeds command limit".into());
        }

        match c {
            b'M' | b'm' => {
                let rel = c == b'm';
                let x = cur.req_number()?;
                let y = cur.req_number()?;
                let p = if rel { (pen.0 + x, pen.1 + y) } else { (x, y) };
                let p = (check_coord(p.0, "M x")?, check_coord(p.1, "M y")?);
                out.push(SvgCmd::MoveTo(p.0, p.1));
                pen = p;
                sub_start = p;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                // Subsequent coordinate pairs after M/m are implicit L/l.
                cmd = Some(if rel { b'l' } else { b'L' });
            }
            b'L' | b'l' => {
                let rel = c == b'l';
                let x = cur.req_number()?;
                let y = cur.req_number()?;
                let p = if rel { (pen.0 + x, pen.1 + y) } else { (x, y) };
                let p = (check_coord(p.0, "L x")?, check_coord(p.1, "L y")?);
                out.push(SvgCmd::LineTo(p.0, p.1));
                pen = p;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'H' | b'h' => {
                let rel = c == b'h';
                let x = cur.req_number()?;
                let nx = check_coord(if rel { pen.0 + x } else { x }, "H x")?;
                out.push(SvgCmd::LineTo(nx, pen.1));
                pen.0 = nx;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'V' | b'v' => {
                let rel = c == b'v';
                let y = cur.req_number()?;
                let ny = check_coord(if rel { pen.1 + y } else { y }, "V y")?;
                out.push(SvgCmd::LineTo(pen.0, ny));
                pen.1 = ny;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'C' | b'c' => {
                let rel = c == b'c';
                let x1 = cur.req_number()?;
                let y1 = cur.req_number()?;
                let x2 = cur.req_number()?;
                let y2 = cur.req_number()?;
                let x = cur.req_number()?;
                let y = cur.req_number()?;
                let (c1, c2, end) = if rel {
                    ((pen.0 + x1, pen.1 + y1), (pen.0 + x2, pen.1 + y2), (pen.0 + x, pen.1 + y))
                } else {
                    ((x1, y1), (x2, y2), (x, y))
                };
                check_coord(c1.0, "C")?;
                check_coord(c1.1, "C")?;
                check_coord(c2.0, "C")?;
                check_coord(c2.1, "C")?;
                check_coord(end.0, "C")?;
                check_coord(end.1, "C")?;
                out.push(SvgCmd::CubicTo(c1.0, c1.1, c2.0, c2.1, end.0, end.1));
                last_cubic_ctrl = Some(c2);
                last_quad_ctrl = None;
                pen = end;
            }
            b'S' | b's' => {
                let rel = c == b's';
                let x2 = cur.req_number()?;
                let y2 = cur.req_number()?;
                let x = cur.req_number()?;
                let y = cur.req_number()?;
                let c1 = match last_cubic_ctrl {
                    Some((lx, ly)) => (2.0 * pen.0 - lx, 2.0 * pen.1 - ly),
                    None => pen,
                };
                let (c2, end) = if rel {
                    ((pen.0 + x2, pen.1 + y2), (pen.0 + x, pen.1 + y))
                } else {
                    ((x2, y2), (x, y))
                };
                check_coord(c1.0, "S")?;
                check_coord(c1.1, "S")?;
                check_coord(c2.0, "S")?;
                check_coord(c2.1, "S")?;
                check_coord(end.0, "S")?;
                check_coord(end.1, "S")?;
                out.push(SvgCmd::CubicTo(c1.0, c1.1, c2.0, c2.1, end.0, end.1));
                last_cubic_ctrl = Some(c2);
                last_quad_ctrl = None;
                pen = end;
            }
            b'Q' | b'q' => {
                let rel = c == b'q';
                let qx = cur.req_number()?;
                let qy = cur.req_number()?;
                let x = cur.req_number()?;
                let y = cur.req_number()?;
                let (q, end) = if rel {
                    ((pen.0 + qx, pen.1 + qy), (pen.0 + x, pen.1 + y))
                } else {
                    ((qx, qy), (x, y))
                };
                check_coord(q.0, "Q")?;
                check_coord(q.1, "Q")?;
                check_coord(end.0, "Q")?;
                check_coord(end.1, "Q")?;
                let c1 = (pen.0 + (2.0 / 3.0) * (q.0 - pen.0), pen.1 + (2.0 / 3.0) * (q.1 - pen.1));
                let c2 = (end.0 + (2.0 / 3.0) * (q.0 - end.0), end.1 + (2.0 / 3.0) * (q.1 - end.1));
                out.push(SvgCmd::CubicTo(c1.0, c1.1, c2.0, c2.1, end.0, end.1));
                last_quad_ctrl = Some(q);
                last_cubic_ctrl = None;
                pen = end;
            }
            b'T' | b't' => {
                let rel = c == b't';
                let x = cur.req_number()?;
                let y = cur.req_number()?;
                let q = match last_quad_ctrl {
                    Some((lx, ly)) => (2.0 * pen.0 - lx, 2.0 * pen.1 - ly),
                    None => pen,
                };
                let end = if rel { (pen.0 + x, pen.1 + y) } else { (x, y) };
                check_coord(q.0, "T")?;
                check_coord(q.1, "T")?;
                check_coord(end.0, "T")?;
                check_coord(end.1, "T")?;
                let c1 = (pen.0 + (2.0 / 3.0) * (q.0 - pen.0), pen.1 + (2.0 / 3.0) * (q.1 - pen.1));
                let c2 = (end.0 + (2.0 / 3.0) * (q.0 - end.0), end.1 + (2.0 / 3.0) * (q.1 - end.1));
                out.push(SvgCmd::CubicTo(c1.0, c1.1, c2.0, c2.1, end.0, end.1));
                last_quad_ctrl = Some(q);
                last_cubic_ctrl = None;
                pen = end;
            }
            b'A' | b'a' => {
                let rel = c == b'a';
                let rx = check_coord(cur.req_number()?, "A rx")?;
                let ry = check_coord(cur.req_number()?, "A ry")?;
                let rot_deg = check_coord(cur.req_number()?, "A rot")?;
                let large_arc = cur.req_flag()?;
                let sweep = cur.req_flag()?;
                let x = cur.req_number()?;
                let y = cur.req_number()?;
                let end = if rel { (pen.0 + x, pen.1 + y) } else { (x, y) };
                let end = (check_coord(end.0, "A x")?, check_coord(end.1, "A y")?);
                emit_svg_arc(&mut out, pen, end, rx, ry, rot_deg, large_arc, sweep, max_cmds)?;
                pen = end;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'Z' | b'z' => {
                out.push(SvgCmd::Close);
                pen = sub_start;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                cmd = None;
            }
            _ => return Err(format!("unknown SVG path command '{}'", c as char)),
        }
    }
    Ok(out)
}

/// Converts an SVG elliptical arc (W3C SVG 1.1 F.6.5/F.6.6) into <= 4 cubic Bézier segments.
#[allow(clippy::too_many_arguments)]
fn emit_svg_arc(
    out: &mut Vec<SvgCmd>,
    p0: (f64, f64),
    p1: (f64, f64),
    rx_in: f64,
    ry_in: f64,
    rot_deg: f64,
    large_arc: bool,
    sweep: bool,
    max_cmds: usize,
) -> Result<(), String> {
    if (p1.0 - p0.0).hypot(p1.1 - p0.1) < 1e-9 {
        return Ok(());
    }
    let mut rx = rx_in.abs();
    let mut ry = ry_in.abs();
    if rx < 1e-9 || ry < 1e-9 {
        if out.len() >= max_cmds {
            return Err("SVG path exceeds command limit".into());
        }
        out.push(SvgCmd::LineTo(p1.0, p1.1));
        return Ok(());
    }

    let phi = rot_deg.to_radians();
    let (sp, cp) = phi.sin_cos();
    let dx2 = (p0.0 - p1.0) * 0.5;
    let dy2 = (p0.1 - p1.1) * 0.5;
    let x1p = cp * dx2 + sp * dy2;
    let y1p = -sp * dx2 + cp * dy2;

    // Scale up radii if too small to bridge p0..p1 (F.6.6.3).
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }

    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let den = (rx2 * y1p2 + ry2 * x1p2).max(1e-18);
    let coef = (num / den).sqrt() * if large_arc == sweep { -1.0 } else { 1.0 };
    let cxp = coef * (rx * y1p / ry);
    let cyp = coef * (-ry * x1p / rx);

    let cx = cp * cxp - sp * cyp + (p0.0 + p1.0) * 0.5;
    let cy = sp * cxp + cp * cyp + (p0.1 + p1.1) * 0.5;

    let vec_angle = |ux: f64, uy: f64, vx: f64, vy: f64| -> f64 {
        let dot = ux * vx + uy * vy;
        let len = (ux * ux + uy * uy).sqrt() * (vx * vx + vy * vy).sqrt();
        if len < 1e-12 {
            return 0.0;
        }
        let ang = (dot / len).clamp(-1.0, 1.0).acos();
        if ux * vy - uy * vx < 0.0 { -ang } else { ang }
    };

    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let vx = (-x1p - cxp) / rx;
    let vy = (-y1p - cyp) / ry;
    let theta1 = vec_angle(1.0, 0.0, ux, uy);
    let mut dtheta = vec_angle(ux, uy, vx, vy);
    if !sweep && dtheta > 0.0 {
        dtheta -= TAU;
    } else if sweep && dtheta < 0.0 {
        dtheta += TAU;
    }

    let segs = ((dtheta.abs() / FRAC_PI_2).ceil() as usize).clamp(1, 4);
    let step = dtheta / segs as f64;
    let alpha = (4.0 / 3.0) * (step * 0.25).tan();
    let map = |ex: f64, ey: f64| -> (f64, f64) {
        let sx = rx * ex;
        let sy = ry * ey;
        (cp * sx - sp * sy + cx, sp * sx + cp * sy + cy)
    };

    let mut cur_a = theta1;
    for i in 0..segs {
        if out.len() >= max_cmds {
            return Err("SVG path exceeds command limit".into());
        }
        let next_a = cur_a + step;
        let (s0, c0) = cur_a.sin_cos();
        let (s1, c1) = next_a.sin_cos();
        let c1_pt = map(c0 - alpha * s0, s0 + alpha * c0);
        let c2_pt = map(c1 + alpha * s1, s1 - alpha * c1);
        let end_pt = if i + 1 == segs { p1 } else { map(c1, s1) };
        out.push(SvgCmd::CubicTo(c1_pt.0, c1_pt.1, c2_pt.0, c2_pt.1, end_pt.0, end_pt.1));
        cur_a = next_a;
    }
    Ok(())
}

/// Transforms a slice of [`SvgCmd`] by `xf` and computes its bounding box `[min_x, min_y, max_x, max_y]`.
pub(crate) fn transform_cmds(cmds: &[SvgCmd], xf: &Affine2D) -> Result<(Vec<SvgCmd>, Option<[f64; 4]>), String> {
    let mut out = Vec::with_capacity(cmds.len());
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    let mut any = false;
    let mut add = |x: f64, y: f64| -> Result<(f64, f64), String> {
        let (nx, ny) = apply(xf, x, y);
        let nx = check_coord(nx, "transformed x")?;
        let ny = check_coord(ny, "transformed y")?;
        any = true;
        x0 = x0.min(nx);
        y0 = y0.min(ny);
        x1 = x1.max(nx);
        y1 = y1.max(ny);
        Ok((nx, ny))
    };
    for &c in cmds {
        match c {
            SvgCmd::MoveTo(x, y) => {
                let (nx, ny) = add(x, y)?;
                out.push(SvgCmd::MoveTo(nx, ny));
            }
            SvgCmd::LineTo(x, y) => {
                let (nx, ny) = add(x, y)?;
                out.push(SvgCmd::LineTo(nx, ny));
            }
            SvgCmd::CubicTo(a, b, c2, d2, e, f) => {
                let p1 = add(a, b)?;
                let p2 = add(c2, d2)?;
                let p3 = add(e, f)?;
                out.push(SvgCmd::CubicTo(p1.0, p1.1, p2.0, p2.1, p3.0, p3.1));
            }
            SvgCmd::Close => out.push(SvgCmd::Close),
        }
    }
    Ok((out, any.then_some([x0, y0, x1, y1])))
}

/// Parses an SVG/CSS color string (`#rgb`, `#rrggbb`, `#rgba`, `#rrggbbaa`,
/// `rgb(...)`, `rgba(...)`, `transparent`, or standard SVG color names).
/// Returns `Ok(None)` for `"none"` or `"transparent"`.
pub(crate) fn parse_color(s: &str) -> Option<Rgba> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") {
        return None;
    }
    if s.eq_ignore_ascii_case("transparent") {
        return Some(rgba(0, 0, 0, 0));
    }
    if let Some(hex) = s.strip_prefix('#') {
        if !hex.is_ascii() {
            return None;
        }
        return match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                Some(rgba(r, g, b, 255))
            }
            4 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                let a = u8::from_str_radix(&hex[3..4], 16).ok()? * 17;
                Some(rgba(r, g, b, a))
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some(rgba(r, g, b, 255))
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
                Some(rgba(r, g, b, a))
            }
            _ => None,
        };
    }
    let lower = s.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))
        .and_then(|v| v.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c == '/' || c.is_ascii_whitespace())
            .filter(|t| !t.is_empty())
            .collect();
        if parts.len() < 3 || parts.len() > 4 {
            return None;
        }
        let chan = |t: &str| -> Option<u8> {
            if let Some(p) = t.strip_suffix('%') {
                let v = p.parse::<f64>().ok().filter(|v| v.is_finite())?;
                Some((v.clamp(0.0, 100.0) * 2.55).round() as u8)
            } else {
                let v = t.parse::<f64>().ok().filter(|v| v.is_finite())?;
                Some(v.clamp(0.0, 255.0).round() as u8)
            }
        };
        let r = chan(parts[0])?;
        let g = chan(parts[1])?;
        let b = chan(parts[2])?;
        let a = if let Some(ap) = parts.get(3) {
            if let Some(p) = ap.strip_suffix('%') {
                let v = p.parse::<f64>().ok().filter(|v| v.is_finite())?;
                (v.clamp(0.0, 100.0) * 2.55).round() as u8
            } else {
                let v = ap.parse::<f64>().ok().filter(|v| v.is_finite())?;
                (v.clamp(0.0, 1.0) * 255.0).round() as u8
            }
        } else {
            255
        };
        return Some(rgba(r, g, b, a));
    }
    named_color(&lower).map(|rgb24| (rgb24 << 8) | 0xFF)
}

fn named_color(name: &str) -> Option<u32> {
    Some(match name {
        "black" => 0x000000,
        "white" => 0xFFFFFF,
        "red" => 0xFF0000,
        "green" => 0x008000,
        "lime" => 0x00FF00,
        "blue" => 0x0000FF,
        "yellow" => 0xFFFF00,
        "cyan" | "aqua" => 0x00FFFF,
        "magenta" | "fuchsia" => 0xFF00FF,
        "silver" => 0xC0C0C0,
        "gray" | "grey" => 0x808080,
        "darkgray" | "darkgrey" => 0xA9A9A9,
        "lightgray" | "lightgrey" => 0xD3D3D3,
        "dimgray" | "dimgrey" => 0x696969,
        "maroon" => 0x800000,
        "olive" => 0x808000,
        "purple" => 0x800080,
        "teal" => 0x008080,
        "navy" => 0x000080,
        "orange" => 0xFFA500,
        "darkorange" => 0xFF8C00,
        "gold" => 0xFFD700,
        "pink" => 0xFFC0CB,
        "hotpink" => 0xFF69B4,
        "crimson" => 0xDC143C,
        "coral" => 0xFF7F50,
        "tomato" => 0xFF6347,
        "salmon" => 0xFA8072,
        "brown" => 0xA52A2A,
        "sienna" => 0xA0522D,
        "chocolate" => 0xD2691E,
        "tan" => 0xD2B48C,
        "beige" => 0xF5F5DC,
        "ivory" => 0xFFFFF0,
        "khaki" => 0xF0E68C,
        "indigo" => 0x4B0082,
        "violet" => 0xEE82EE,
        "plum" => 0xDDA0DD,
        "orchid" => 0xDA70D6,
        "skyblue" => 0x87CEEB,
        "steelblue" => 0x4682B4,
        "royalblue" => 0x4169E1,
        "dodgerblue" => 0x1E90FF,
        "cornflowerblue" => 0x6495ED,
        "deepskyblue" => 0x00BFFF,
        "lightblue" => 0xADD8E6,
        "darkblue" => 0x00008B,
        "midnightblue" => 0x191970,
        "turquoise" => 0x40E0D0,
        "seagreen" => 0x2E8B57,
        "forestgreen" => 0x228B22,
        "darkgreen" => 0x006400,
        "lightgreen" => 0x90EE90,
        "yellowgreen" => 0x9ACD32,
        "darkred" => 0x8B0000,
        "firebrick" => 0xB22222,
        "slategray" | "slategrey" => 0x708090,
        "whitesmoke" => 0xF5F5F5,
        "gainsboro" => 0xDCDCDC,
        "lavender" => 0xE6E6FA,
        _ => return None,
    })
}

/// Byte cursor for SVG number streams (handles compact syntax like `M10-20.5.3e-2` and arc flags `105`).
pub(crate) struct NumCursor<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> NumCursor<'a> {
    pub(crate) fn new(s: &'a str) -> Self {
        Self { b: s.as_bytes(), i: 0 }
    }

    pub(crate) fn is_eof(&self) -> bool {
        self.i >= self.b.len()
    }

    pub(crate) fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    pub(crate) fn bump(&mut self) {
        if self.i < self.b.len() {
            self.i += 1;
        }
    }

    pub(crate) fn skip_ws_comma(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_ascii_whitespace() || c == b',' {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    /// Reads an optional next floating-point number; returns `Ok(None)` at EOF.
    pub(crate) fn next_number(&mut self) -> Result<Option<f64>, String> {
        self.skip_ws_comma();
        if self.is_eof() {
            return Ok(None);
        }
        let start = self.i;
        // Detect explicit NaN / Inf tokens so they produce a clear error.
        if let Some(c) = self.peek() {
            if c == b'+' || c == b'-' {
                self.i += 1;
            }
        }
        let mut saw_digit = false;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            saw_digit = true;
            self.i += 1;
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                saw_digit = true;
                self.i += 1;
            }
        }
        if !saw_digit {
            return Err("expected number in SVG coordinate list".into());
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let save = self.i;
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            let mut exp_digits = false;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                exp_digits = true;
                self.i += 1;
            }
            if !exp_digits {
                self.i = save;
            }
        }
        let slice = std::str::from_utf8(&self.b[start..self.i])
            .map_err(|_| "non-UTF-8 number".to_string())?;
        let v = slice
            .parse::<f64>()
            .map_err(|_| format!("invalid number '{slice}'"))?;
        if !v.is_finite() {
            return Err(format!("non-finite number '{slice}'"));
        }
        Ok(Some(v))
    }

    pub(crate) fn req_number(&mut self) -> Result<f64, String> {
        self.next_number()?
            .ok_or_else(|| "unexpected end of SVG path numbers".to_string())
    }

    /// Reads an SVG elliptical arc flag (`'0'` or `'1'`), which may be adjacent to the next token.
    pub(crate) fn req_flag(&mut self) -> Result<bool, String> {
        self.skip_ws_comma();
        match self.peek() {
            Some(b'0') => {
                self.i += 1;
                Ok(false)
            }
            Some(b'1') => {
                self.i += 1;
                Ok(true)
            }
            _ => Err("expected arc flag 0 or 1".into()),
        }
    }
}

/// Converts a circle/ellipse into 4 cubic Bézier segments in SVG user coords.
pub(crate) fn ellipse_cmds(cx: f64, cy: f64, rx: f64, ry: f64) -> Vec<SvgCmd> {
    const K: f64 = 0.552_284_749_830_793_6;
    let kx = rx * K;
    let ky = ry * K;
    vec![
        SvgCmd::MoveTo(cx + rx, cy),
        SvgCmd::CubicTo(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry),
        SvgCmd::CubicTo(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy),
        SvgCmd::CubicTo(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry),
        SvgCmd::CubicTo(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy),
        SvgCmd::Close,
    ]
}

/// Converts a rectangle (with optional corner radii `rx`, `ry`) into SVG path commands.
pub(crate) fn rect_cmds(x: f64, y: f64, w: f64, h: f64, rx: f64, ry: f64) -> Vec<SvgCmd> {
    let rx = rx.max(0.0).min(w * 0.5);
    let ry = ry.max(0.0).min(h * 0.5);
    if rx < 1e-6 || ry < 1e-6 {
        return vec![
            SvgCmd::MoveTo(x, y),
            SvgCmd::LineTo(x + w, y),
            SvgCmd::LineTo(x + w, y + h),
            SvgCmd::LineTo(x, y + h),
            SvgCmd::Close,
        ];
    }
    const K: f64 = 0.552_284_749_830_793_6;
    let kx = rx * K;
    let ky = ry * K;
    let x1 = x + w;
    let y1 = y + h;
    vec![
        SvgCmd::MoveTo(x + rx, y),
        SvgCmd::LineTo(x1 - rx, y),
        SvgCmd::CubicTo(x1 - rx + kx, y, x1, y + ry - ky, x1, y + ry),
        SvgCmd::LineTo(x1, y1 - ry),
        SvgCmd::CubicTo(x1, y1 - ry + ky, x1 - rx + kx, y1, x1 - rx, y1),
        SvgCmd::LineTo(x + rx, y1),
        SvgCmd::CubicTo(x + rx - kx, y1, x, y1 - ry + ky, x, y1 - ry),
        SvgCmd::LineTo(x, y + ry),
        SvgCmd::CubicTo(x, y + ry - ky, x + rx - kx, y, x + rx, y),
        SvgCmd::Close,
    ]
}

/// Converts a slice of [`SvgCmd`] in page-space bottom-left inches into a `GeomSection`
/// relative to `(origin_x, origin_y)` with dimensions `(w, h)`.
pub(crate) fn cmds_to_geom_section(
    cmds_page_in: &[SvgCmd],
    origin_x: f64,
    origin_y: f64,
    w: f64,
    h: f64,
    no_fill: bool,
    no_line: bool,
) -> officina_diagram::model::GeomSection {
    use officina_diagram::model::{GeomRow, GeomSection};
    let inv_w = if w > 1e-9 { 1.0 / w } else { 0.0 };
    let inv_h = if h > 1e-9 { 1.0 / h } else { 0.0 };
    let mut rows = Vec::with_capacity(cmds_page_in.len());
    let mut sub_start: Option<(f64, f64)> = None;
    let mut pen = (0.0f64, 0.0f64);
    for &c in cmds_page_in {
        match c {
            SvgCmd::MoveTo(x, y) => {
                let lx = x - origin_x;
                let ly = y - origin_y;
                rows.push(GeomRow::MoveTo { x: lx, y: ly });
                sub_start = Some((lx, ly));
                pen = (lx, ly);
            }
            SvgCmd::LineTo(x, y) => {
                let lx = x - origin_x;
                let ly = y - origin_y;
                rows.push(GeomRow::LineTo { x: lx, y: ly });
                pen = (lx, ly);
            }
            SvgCmd::CubicTo(x1, y1, x2, y2, x, y) => {
                let (lx1, ly1) = (x1 - origin_x, y1 - origin_y);
                let (lx2, ly2) = (x2 - origin_x, y2 - origin_y);
                let (lx, ly) = (x - origin_x, y - origin_y);
                if inv_w > 0.0 && inv_h > 0.0 {
                    rows.push(GeomRow::RelCubBezTo {
                        x: lx * inv_w,
                        y: ly * inv_h,
                        a: lx1 * inv_w,
                        b: ly1 * inv_h,
                        c: lx2 * inv_w,
                        d: ly2 * inv_h,
                    });
                } else {
                    rows.push(GeomRow::LineTo { x: lx, y: ly });
                }
                pen = (lx, ly);
            }
            SvgCmd::Close => {
                if let Some((sx, sy)) = sub_start {
                    if (pen.0 - sx).hypot(pen.1 - sy) > 1e-6 {
                        rows.push(GeomRow::LineTo { x: sx, y: sy });
                    }
                    pen = (sx, sy);
                }
            }
        }
    }
    GeomSection {
        ix: 0,
        no_fill,
        no_line,
        rows,
        ..Default::default()
    }
}

/// Suppresses unused import warning when `PI` is only referenced in tests.
const _: f64 = PI;
