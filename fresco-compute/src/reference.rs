//! A Rust model of `bin.comp` + `raster.comp`, statement for statement. It is
//! the oracle the executors are checked against, and a plain CPU fallback.

use crate::{Frame, Op, KIND_PATH, KIND_RECT, KIND_TEXTURE, TILE};

/// Branch counters (feature `coverage`): what a corpus actually exercised.
pub mod coverage {
    /// The branches counted, by index.
    pub const NAMES: [&str; 39] = [
        "bin: empty bbox",
        "bin: bbox clipped to the target",
        "bin: bbox inside the target",
        "path: hit",
        "path: miss",
        "outside p0",
        "rect: sharp",
        "rect: rounded",
        "texture",
        "glyph",
        "unknown kind (drawn as a glyph)",
        "texture index past tex_count",
        "texture of zero or > MAX_TEX_DIM size",
        "texel past texel_words",
        "texel: rgba8",
        "texel: r8",
        "fill: outside its clip",
        "fill: block header past texel_words",
        "fill: tile outside its grid",
        "fill: list word past texel_words",
        "fill: line index past its lines",
        "fill: drawn",
        "fill: gradient stops out of range",
        "fill: linear gradient",
        "fill: radial gradient",
        "outside p3 (the op's whole-pixel box: its clip)",
        "push",
        "push past ISOLATE_DEPTH (ignored)",
        "pop",
        "pop with no layer open (ignored)",
        "layer still open after the last op",
        "turned glyph: outside its box",
        "turned glyph",
        "colour glyph",
        "turned colour glyph",
        "texture_xf: outside its box",
        "texture_xf",
        "texture_persp: outside its box",
        "texture_persp",
    ];
    #[cfg(feature = "coverage")]
    static HITS: [std::sync::atomic::AtomicU64; NAMES.len()] =
        [const { std::sync::atomic::AtomicU64::new(0) }; NAMES.len()];

    #[inline(always)]
    pub(crate) fn hit(_i: usize) {
        #[cfg(feature = "coverage")]
        HITS[_i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The counts so far (all zero without the feature).
    pub fn counts() -> [u64; NAMES.len()] {
        #[cfg(feature = "coverage")]
        return std::array::from_fn(|i| HITS[i].load(std::sync::atomic::Ordering::Relaxed));
        #[cfg(not(feature = "coverage"))]
        [0; NAMES.len()]
    }
}
use coverage::hit;

/// `bin.comp`: the tile masks.
pub fn bin(f: &Frame) -> Vec<u32> {
    let h = &f.header;
    let mut mask = vec![0u32; f.mask_words()];
    let (fw, fh) = (h.width as f32, h.height as f32);
    for i in 0..h.op_count as usize {
        let b = f.ops[i].p3;
        let x0 = clamp_(b[0], 0.0, fw) as i32;
        let y0 = clamp_(b[1], 0.0, fh) as i32;
        let x1 = clamp_(b[2], 0.0, fw) as i32;
        let y1 = clamp_(b[3], 0.0, fh) as i32;
        if x1 <= x0 || y1 <= y0 {
            hit(0);
            continue;
        }
        let clipped = !(b[0] >= 0.0 && b[1] >= 0.0 && b[2] <= fw && b[3] <= fh);
        hit(if clipped { 1 } else { 2 });
        let (tx0, ty0) = (x0 as u32 / TILE, y0 as u32 / TILE);
        let (tx1, ty1) = ((x1 - 1) as u32 / TILE, (y1 - 1) as u32 / TILE);
        let (word, bit) = (i / 32, 1u32 << (i % 32));
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                mask[((ty * h.tiles_x + tx) * h.wpt) as usize + word] |= bit;
            }
        }
    }
    mask
}

// The kernels' NaN-defined min/max/clamp (common.glsl), not f32's.
fn min_(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}
fn max_(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}
fn clamp_(v: f32, lo: f32, hi: f32) -> f32 {
    if v >= lo { if v <= hi { v } else { hi } } else { lo }
}

/// raster.comp's `mix_`: a + t * (b - a).
fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + t * (b - a)
}

fn mix4(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    [mix(a[0], b[0], t), mix(a[1], b[1], t), mix(a[2], b[2], t), mix(a[3], b[3], t)]
}

fn texel(f: &Frame, t: [u32; 4], x: i32, y: i32) -> [f32; 4] {
    // GLSL clamp(x, lo, hi) is min(max(x, lo), hi): no panic when hi < lo.
    let x = x.max(0).min(t[1] as i32 - 1);
    let y = y.max(0).min(t[2] as i32 - 1);
    let idx = (y as u32).wrapping_mul(t[1]).wrapping_add(x as u32);
    let dec = &f.lut[..256];
    let wi = t[0].wrapping_add(if t[3] == 0 { idx } else { idx / 4 });
    if wi >= f.header.texel_words {
        hit(13);
        return [0.0; 4];
    }
    if t[3] == 0 {
        hit(14);
        let w = f.texels[wi as usize];
        return [
            dec[(w & 255) as usize],
            dec[((w >> 8) & 255) as usize],
            dec[((w >> 16) & 255) as usize],
            (w >> 24) as f32 * (1.0 / 255.0),
        ];
    }
    hit(15);
    let w = f.texels[wi as usize];
    let v = ((w >> (8 * (idx % 4))) & 255) as f32 * (1.0 / 255.0);
    [v, 0.0, 0.0, 1.0]
}

fn sample_bilinear(f: &Frame, ti: u32, uv: [f32; 2]) -> [f32; 4] {
    if ti >= f.header.tex_count {
        hit(11);
        return [0.0; 4];
    }
    let t = f.tex[ti as usize];
    if t[1] == 0 || t[2] == 0 || t[1] > crate::MAX_TEX_DIM || t[2] > crate::MAX_TEX_DIM {
        hit(12);
        return [0.0; 4];
    }
    let tc = [uv[0] * t[1] as f32 - 0.5, uv[1] * t[2] as f32 - 0.5];
    let fl = [tc[0].floor(), tc[1].floor()];
    let fr = [tc[0] - fl[0], tc[1] - fl[1]];
    let x = clamp_(fl[0], -1.0, t[1] as f32) as i32;
    let y = clamp_(fl[1], -1.0, t[2] as f32) as i32;
    let a = mix4(texel(f, t, x, y), texel(f, t, x + 1, y), fr[0]);
    let b = mix4(texel(f, t, x, y + 1), texel(f, t, x + 1, y + 1), fr[0]);
    mix4(a, b, fr[1])
}

fn inside(r: [f32; 4], pc: [f32; 2]) -> bool {
    pc[0] >= r[0] && pc[0] < r[0] + r[2] && pc[1] >= r[1] && pc[1] < r[1] + r[3]
}

/// `raster.comp`'s `fill_shade`: a filled path's colour at `pc`.
fn fill_shade(f: &Frame, o: &Op, pc: [f32; 2]) -> [f32; 4] {
    use crate::fill::{coverage, fill_line, ENTRY_WORDS, HEADER_WORDS, MAX_GRID, MAX_TILE_SEGMENTS};
    let c = o.p0;
    if !(pc[0] >= c[0] && pc[0] < c[2] && pc[1] >= c[1] && pc[1] < c[3]) {
        hit(16);
        return [0.0; 4];
    }
    let tw_ = f.header.texel_words;
    let t = |i: u32| f.texels[i as usize];
    let b = o.meta[1];
    if b >= tw_ || tw_ - b < HEADER_WORDS {
        hit(17);
        return [0.0; 4];
    }
    let (tx0, ty0, gw, gh) = (t(b), t(b + 1), t(b + 2), t(b + 3));
    let (sbase, scount, rule) = (t(b + 4), t(b + 5), t(b + 6));
    let px = pc[0] - 0.5;
    let py = pc[1] - 0.5;
    let (x, y) = (px as u32, py as u32);
    let tx = (x / TILE).wrapping_sub(tx0);
    let ty = (y / TILE).wrapping_sub(ty0);
    if gw > MAX_GRID || gh > MAX_GRID || tx >= gw || ty >= gh || sbase > tw_ || scount > (tw_ - sbase) / 4 {
        hit(18);
        return [0.0; 4];
    }
    let idx = ty * gw + tx;
    if idx >= (tw_ - b - HEADER_WORDS) / ENTRY_WORDS {
        hit(18);
        return [0.0; 4];
    }
    let e = b + HEADER_WORDS + idx * ENTRY_WORDS;
    let ls = t(e);
    let mut lc = t(e + 1);
    if lc > MAX_TILE_SEGMENTS {
        lc = MAX_TILE_SEGMENTS;
    }
    let mut acc = f32::from_bits(t(e + 2 + y % TILE));
    if ls > tw_ || lc > tw_ - ls {
        hit(19);
        lc = 0;
    }
    for k in 0..lc {
        let si = t(ls + k);
        if si >= scount {
            hit(20);
            continue;
        }
        let w = sbase + si * 4;
        let s = [f32::from_bits(t(w)), f32::from_bits(t(w + 1)), f32::from_bits(t(w + 2)), f32::from_bits(t(w + 3))];
        acc += fill_line(s, px, py);
    }
    hit(21);
    let cov = coverage(acc, rule == 1);
    let paint = t(b + 8);
    if paint == crate::fill::PAINT_SOLID {
        return [o.p1[0], o.p1[1], o.p1[2], o.p1[3] * cov];
    }
    let (sat, n) = (t(b + 9), t(b + 10));
    if n == 0 || n > crate::fill::MAX_STOPS || sat > tw_ || n * crate::fill::STOP_WORDS > tw_ - sat {
        hit(22);
        return [0.0; 4];
    }
    let m: Vec<f32> = (11..17).map(|k| f32::from_bits(t(b + k))).collect();
    let u = m[0] * pc[0] + m[1] * pc[1] + m[2];
    let gt = if paint == crate::fill::PAINT_LINEAR {
        hit(23);
        u
    } else {
        hit(24);
        let v = m[3] * pc[0] + m[4] * pc[1] + m[5];
        (u * u + v * v).sqrt()
    };
    let stops: Vec<(f32, [f32; 4])> = (0..n)
        .map(|i| {
            let w = sat + i * crate::fill::STOP_WORDS;
            (f32::from_bits(t(w)), [1, 2, 3, 4].map(|k| f32::from_bits(t(w + k))))
        })
        .collect();
    let c = crate::fill::gradient_at(&stops, gt);
    let lin = |v: f32| crate::fill::srgb_channel(&f.lut, v);
    [lin(c[0]), lin(c[1]), lin(c[2]), c[3] * o.p1[3] * cov]
}

/// raster.comp's `glyph_texel`: a texel of the glyph box, zero outside it.
#[allow(clippy::too_many_arguments)]
fn glyph_texel(f: &Frame, t: [u32; 4], u: u32, v: u32, gw: i32, gh: i32, x: i32, y: i32) -> f32 {
    if x < 0 || y < 0 || x >= gw || y >= gh {
        return 0.0;
    }
    texel(f, t, (u as i32).wrapping_add(x), (v as i32).wrapping_add(y))[0]
}

/// A colour glyph's texel, premultiplied, zero outside the glyph.
fn glyph_rgba(f: &Frame, t: [u32; 4], u: u32, v: u32, gw: i32, gh: i32, x: i32, y: i32) -> [f32; 4] {
    if x < 0 || y < 0 || x >= gw || y >= gh {
        return [0.0; 4];
    }
    let c = texel(f, t, (u as i32).wrapping_add(x), (v as i32).wrapping_add(y));
    [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]]
}

/// raster.comp's `glyph_xf`: a glyph under a 2x2 turn ([`crate::KIND_GLYPH_XF`]).
fn glyph_xf(f: &Frame, o: &Op, pc: [f32; 2]) -> [f32; 4] {
    let (p0, p2) = (o.p0, o.p2);
    let d = [pc[0] - p0[0], pc[1] - p0[1]];
    let lx = p2[0] * d[0] + p2[1] * d[1];
    let ly = p2[2] * d[0] + p2[3] * d[1];
    if !(lx >= -0.5 && lx < p0[2] + 0.5 && ly >= -0.5 && ly < p0[3] + 0.5) {
        hit(31);
        return [0.0; 4];
    }
    let ti = o.meta[1];
    if ti >= f.header.tex_count {
        hit(11);
        return [0.0; 4];
    }
    let t = f.tex[ti as usize];
    if t[1] == 0 || t[2] == 0 || t[1] > crate::MAX_TEX_DIM || t[2] > crate::MAX_TEX_DIM {
        hit(12);
        return [0.0; 4];
    }
    hit(32);
    let max = crate::MAX_TEX_DIM as f32;
    let (fw, fh) = (clamp_(p0[2], 0.0, max), clamp_(p0[3], 0.0, max));
    let (gw, gh) = (fw as i32, fh as i32);
    let (u, v) = (o.meta[2].min(crate::MAX_TEX_DIM), o.meta[3].min(crate::MAX_TEX_DIM));
    let (tx, ty) = (lx - 0.5, ly - 0.5);
    let (flx, fly) = (tx.floor(), ty.floor());
    let (ax, ay) = (tx - flx, ty - fly);
    let x = clamp_(flx, -1.0, fw) as i32;
    let y = clamp_(fly, -1.0, fh) as i32;
    if t[3] == 0 {
        hit(34);
        let qa = mix4(glyph_rgba(f, t, u, v, gw, gh, x, y), glyph_rgba(f, t, u, v, gw, gh, x + 1, y), ax);
        let qb = mix4(glyph_rgba(f, t, u, v, gw, gh, x, y + 1), glyph_rgba(f, t, u, v, gw, gh, x + 1, y + 1), ax);
        let q = mix4(qa, qb, ay);
        if q[3] <= 0.0 {
            return [0.0; 4];
        }
        return [q[0] / q[3], q[1] / q[3], q[2] / q[3], q[3] * o.p1[3]];
    }
    let c00 = glyph_texel(f, t, u, v, gw, gh, x, y);
    let c10 = glyph_texel(f, t, u, v, gw, gh, x + 1, y);
    let c01 = glyph_texel(f, t, u, v, gw, gh, x, y + 1);
    let c11 = glyph_texel(f, t, u, v, gw, gh, x + 1, y + 1);
    let a = mix(c00, c10, ax);
    let b = mix(c01, c11, ax);
    let cov = mix(a, b, ay);
    [o.p1[0], o.p1[1], o.p1[2], o.p1[3] * cov]
}

fn premul(c: [f32; 4]) -> [f32; 4] {
    [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]]
}

fn sample_subrect_premul(f: &Frame, t: [u32; 4], uv_rect: [f32; 4], q: [f32; 2]) -> [f32; 4] {
    let u0 = clamp_(uv_rect[0], 0.0, 1.0);
    let v0 = clamp_(uv_rect[1], 0.0, 1.0);
    let u1 = clamp_(uv_rect[2], u0, 1.0);
    let v1 = clamp_(uv_rect[3], v0, 1.0);
    let uv = [u0 + q[0] * (u1 - u0), v0 + q[1] * (v1 - v0)];
    let (fw, fh) = (t[1] as f32, t[2] as f32);
    let (max_x, max_y) = (t[1] as i32 - 1, t[2] as i32 - 1);
    let x0 = clamp_((u0 * fw).floor(), 0.0, max_x as f32) as i32;
    let y0 = clamp_((v0 * fh).floor(), 0.0, max_y as f32) as i32;
    let x1 = clamp_(-(-(u1 * fw)).floor() - 1.0, x0 as f32, max_x as f32) as i32;
    let y1 = clamp_(-(-(v1 * fh)).floor() - 1.0, y0 as f32, max_y as f32) as i32;
    let tc = [uv[0] * fw - 0.5, uv[1] * fh - 0.5];
    let fl = [tc[0].floor(), tc[1].floor()];
    let fr = [tc[0] - fl[0], tc[1] - fl[1]];
    let x = clamp_(fl[0], -1.0, fw) as i32;
    let y = clamp_(fl[1], -1.0, fh) as i32;
    let (cx0, cx1) = (x.max(x0).min(x1), (x + 1).max(x0).min(x1));
    let (cy0, cy1) = (y.max(y0).min(y1), (y + 1).max(y0).min(y1));
    let a = mix4(premul(texel(f, t, cx0, cy0)), premul(texel(f, t, cx1, cy0)), fr[0]);
    let b = mix4(premul(texel(f, t, cx0, cy1)), premul(texel(f, t, cx1, cy1)), fr[0]);
    mix4(a, b, fr[1])
}

/// raster.comp's `texture_quad`: affine ([`crate::KIND_TEXTURE_XF`]) and
/// projective ([`crate::KIND_TEXTURE_PERSP`]) textured quads with analytic
/// 1-pixel edge anti-aliasing, clamped premultiplied bilinear sub-rect
/// sampling, and straight-alpha opacity.
fn texture_quad(f: &Frame, o: &Op, pc: [f32; 2]) -> [f32; 4] {
    let is_xf = o.meta[0] == crate::KIND_TEXTURE_XF;
    let (p0, p1, p2) = (o.p0, o.p1, o.p2);
    let (mut dx_px, mut dy_px) = (-1.0f32, -1.0f32);
    let mut q = [0.0f32; 2];
    let uv_rect = if is_xf {
        let d = [pc[0] - p0[0], pc[1] - p0[1]];
        let lx = p2[0] * d[0] + p2[1] * d[1];
        let ly = p2[2] * d[0] + p2[3] * d[1];
        let sx = (p2[0] * p2[0] + p2[1] * p2[1]).sqrt();
        let sy = (p2[2] * p2[2] + p2[3] * p2[3]).sqrt();
        if sx > 0.0 && sy > 0.0 {
            dx_px = min_(lx, p0[2] - lx) / sx;
            dy_px = min_(ly, p0[3] - ly) / sy;
            if dx_px > -0.5 && dy_px > -0.5 {
                q = [clamp_(lx / p0[2], 0.0, 1.0), clamp_(ly / p0[3], 0.0, 1.0)];
            }
        }
        p1
    } else {
        let xp = p0[0] * pc[0] + p0[1] * pc[1] + p0[2];
        let yp = p1[0] * pc[0] + p1[1] * pc[1] + p1[2];
        let wp = p0[3] * pc[0] + p1[3] * pc[1] + f32::from_bits(o.meta[3]);
        if wp > 1e-6 && wp < 1e38 {
            let qx = xp / wp;
            let qy = yp / wp;
            let ax = p0[0] - qx * p0[3];
            let bx = p0[1] - qx * p1[3];
            let ay = p1[0] - qy * p0[3];
            let by = p1[1] - qy * p1[3];
            let sx_w = (ax * ax + bx * bx).sqrt();
            let sy_w = (ay * ay + by * by).sqrt();
            if sx_w > 0.0 && sx_w < 1e38 && sy_w > 0.0 && sy_w < 1e38 {
                dx_px = (min_(qx, 1.0 - qx) * wp) / sx_w;
                dy_px = (min_(qy, 1.0 - qy) * wp) / sy_w;
                q = [clamp_(qx, 0.0, 1.0), clamp_(qy, 0.0, 1.0)];
            }
        }
        p2
    };
    if !(dx_px > -0.5 && dy_px > -0.5) {
        hit(if is_xf { 35 } else { 37 });
        return [0.0; 4];
    }
    let edge_cov = clamp_(dx_px + 0.5, 0.0, 1.0) * clamp_(dy_px + 0.5, 0.0, 1.0);
    let ti = o.meta[1];
    if ti >= f.header.tex_count {
        hit(11);
        return [0.0; 4];
    }
    let t = f.tex[ti as usize];
    if t[1] == 0 || t[2] == 0 || t[1] > crate::MAX_TEX_DIM || t[2] > crate::MAX_TEX_DIM {
        hit(12);
        return [0.0; 4];
    }
    hit(if is_xf { 36 } else { 38 });
    let c = sample_subrect_premul(f, t, uv_rect, q);
    if c[3] <= 0.0 {
        return [0.0; 4];
    }
    let opacity = clamp_(f32::from_bits(o.meta[2]), 0.0, 1.0);
    [c[0] / c[3], c[1] / c[3], c[2] / c[3], c[3] * opacity * edge_cov]
}

/// One op's straight-alpha colour at pixel centre `pc`.
pub fn shade(f: &Frame, o: &Op, pc: [f32; 2]) -> [f32; 4] {
    // The op's whole-pixel box is also its clip: nothing is drawn outside
    // it (an ordered compare, so a NaN box draws nothing).
    let b = o.p3;
    if !(pc[0] >= b[0] && pc[0] < b[2] && pc[1] >= b[1] && pc[1] < b[3]) {
        hit(25);
        return [0.0; 4];
    }
    let kind = o.meta[0];
    if kind == crate::KIND_FILL {
        return fill_shade(f, o, pc);
    }
    if kind == KIND_PATH {
        let v = [pc[0] - o.p0[0], pc[1] - o.p0[1]];
        let lx = o.p2[0] * v[0] + o.p2[1] * v[1];
        let ly = o.p2[0] * v[1] - o.p2[1] * v[0];
        let (hl, hw) = (o.p0[2] * 0.5, o.p0[3] * 0.5);
        if lx >= -hl && lx < hl && ly >= -hw && ly < hw {
            hit(3);
            return o.p1;
        }
        hit(4);
        return [0.0; 4];
    }
    if kind == crate::KIND_GLYPH_XF {
        return glyph_xf(f, o, pc);
    }
    if kind == crate::KIND_TEXTURE_XF || kind == crate::KIND_TEXTURE_PERSP {
        return texture_quad(f, o, pc);
    }
    if !inside(o.p0, pc) {
        hit(5);
        return [0.0; 4];
    }
    if kind == KIND_RECT {
        let radius = o.p2[0];
        if radius <= 0.0 {
            hit(6);
            return o.p1;
        }
        hit(7);
        let half = [o.p0[2] * 0.5, o.p0[3] * 0.5];
        let r = min_(radius, min_(half[0], half[1]));
        let p = [(pc[0] - o.p0[0]) - half[0], (pc[1] - o.p0[1]) - half[1]];
        let q = [p[0].abs() - half[0] + r, p[1].abs() - half[1] + r];
        let qp = [max_(q[0], 0.0), max_(q[1], 0.0)];
        let lq = (qp[0] * qp[0] + qp[1] * qp[1]).sqrt();
        let d = min_(max_(q[0], q[1]), 0.0) + lq - r;
        let mut aa = 1.0;
        if q[0] > 0.0 && q[1] > 0.0 {
            aa = (q[0] + q[1]) / lq;
        }
        let alpha = clamp_(0.5 - d / aa, 0.0, 1.0);
        return [o.p1[0], o.p1[1], o.p1[2], o.p1[3] * alpha];
    }
    let t = [(pc[0] - o.p0[0]) / o.p0[2], (pc[1] - o.p0[1]) / o.p0[3]];
    if kind == KIND_TEXTURE {
        hit(8);
        return sample_bilinear(f, o.meta[1], t);
    }
    // KIND_GLYPH, and as the kernel does, any other kind.
    hit(if kind == crate::KIND_GLYPH { 9 } else { 10 });
    let uv = [mix(o.p2[0], o.p2[2], t[0]), mix(o.p2[1], o.p2[3], t[1])];
    let c = sample_bilinear(f, o.meta[1], uv);
    if o.meta[1] < f.header.tex_count && f.tex[o.meta[1] as usize][3] == 0 {
        hit(33);
        return [c[0], c[1], c[2], c[3] * o.p1[3]];
    }
    [o.p1[0], o.p1[1], o.p1[2], o.p1[3] * c[0]]
}

/// raster.comp's colour and layer stack (`KIND_PUSH` / `KIND_POP`).
struct Layers {
    dst: [f32; 3],
    da: f32,
    /// Open layers, newest last: what was under each, and its opacity.
    stack: Vec<([f32; 4], f32)>,
    over: u32,
}

impl Layers {
    fn new(dst: [f32; 3], da: f32) -> Self {
        Layers { dst, da, stack: Vec::with_capacity(crate::ISOLATE_DEPTH as usize), over: 0 }
    }

    /// Src-over one shaded op.
    fn blend(&mut self, s: [f32; 4]) {
        for c in 0..3 {
            self.dst[c] = s[c] * s[3] + self.dst[c] * (1.0 - s[3]);
        }
        self.da = s[3] + self.da * (1.0 - s[3]);
    }

    /// A PUSH or POP: applied, true; any other kind: false.
    fn op(&mut self, f: &Frame, o: &Op, pc: [f32; 2]) -> bool {
        match o.meta[0] {
            crate::KIND_PUSH | crate::KIND_PUSH_MASK => {
                hit(26);
                if self.stack.len() as u32 >= crate::ISOLATE_DEPTH {
                    hit(27);
                    self.over += 1;
                } else {
                    let [r, g, b] = self.dst;
                    self.stack.push(([r, g, b, self.da], clamp_(if o.meta[0] == crate::KIND_PUSH_MASK { fill_shade(f, o, pc)[3] } else { o.p1[0] }, 0.0, 1.0)));
                    self.dst = [0.0; 3];
                    self.da = 0.0;
                }
                true
            }
            crate::KIND_POP => {
                hit(28);
                if self.over > 0 {
                    self.over -= 1;
                } else if !self.stack.is_empty() {
                    self.pop();
                } else {
                    hit(29);
                }
                true
            }
            _ => false,
        }
    }

    fn pop(&mut self) {
        let (s, o) = self.stack.pop().unwrap();
        let ga = self.da * o;
        for c in 0..3 {
            self.dst[c] = self.dst[c] * o + s[c] * (1.0 - ga);
        }
        self.da = ga + s[3] * (1.0 - ga);
    }

    /// Layers still open after the last op are blended.
    fn finish(&mut self) {
        while !self.stack.is_empty() {
            hit(30);
            self.pop();
        }
    }
}

/// Linear to an sRGB byte through the LUT's thresholds.
pub fn encode(lut: &[f32], v: f32) -> u32 {
    let enc = &lut[256..];
    let mut lo = 0u32;
    let mut step = 128u32;
    while step > 0 {
        if lo + step <= 255 && v >= enc[(lo + step - 1) as usize] {
            lo += step;
        }
        step /= 2;
    }
    lo
}

/// `raster.comp` for one pixel.
pub fn pixel(f: &Frame, mask: &[u32], x: u32, y: u32) -> u32 {
    let h = &f.header;
    let pc = [x as f32 + 0.5, y as f32 + 0.5];
    let tile = (y / TILE) * h.tiles_x + x / TILE;
    let mut l = Layers::new([h.clear[0], h.clear[1], h.clear[2]], h.clear[3]);
    for w in 0..h.wpt {
        let mut bits = mask[(tile * h.wpt + w) as usize];
        while bits != 0 {
            let i = bits.trailing_zeros();
            bits &= bits - 1;
            let oi = w * 32 + i;
            if oi >= h.op_count {
                break;
            }
            let o = &f.ops[oi as usize];
            if !l.op(f, o, pc) {
                l.blend(shade(f, o, pc));
            }
        }
    }
    l.finish();
    let (dst, da) = (l.dst, l.da);
    let (r, g, b) = (encode(&f.lut, dst[0]), encode(&f.lut, dst[1]), encode(&f.lut, dst[2]));
    let a = (clamp_(da, 0.0, 1.0) * 255.0 + 0.5) as u32;
    b | (g << 8) | (r << 16) | (a << 24)
}

/// The alpha byte `raster.comp` writes at pixel (`x`, `y`), from the ops
/// whose box covers that pixel as `bin.comp` would bin them, without
/// binning the whole frame. For hit-testing: a pixel a window drew nothing
/// on has alpha 0 (on a transparent clear).
pub fn alpha_at(f: &Frame, x: u32, y: u32) -> u8 {
    let h = &f.header;
    if x >= h.width || y >= h.height {
        return 0;
    }
    let (fw, fh) = (h.width as f32, h.height as f32);
    let pc = [x as f32 + 0.5, y as f32 + 0.5];
    let mut l = Layers::new([h.clear[0], h.clear[1], h.clear[2]], h.clear[3]);
    for o in &f.ops[..(h.op_count as usize).min(f.ops.len())] {
        let b = o.p3;
        let x0 = clamp_(b[0], 0.0, fw) as i32;
        let y0 = clamp_(b[1], 0.0, fh) as i32;
        let x1 = clamp_(b[2], 0.0, fw) as i32;
        let y1 = clamp_(b[3], 0.0, fh) as i32;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        // bin.comp covers whole tiles; an op outside this pixel's tile is
        // not shaded here, and one inside it shades to 0 off its shape.
        let t = |v: u32| v / TILE;
        let (tx, ty) = (t(x), t(y));
        if tx < t(x0 as u32) || tx > t((x1 - 1) as u32) || ty < t(y0 as u32) || ty > t((y1 - 1) as u32) {
            continue;
        }
        if !l.op(f, o, pc) {
            l.blend(shade(f, o, pc));
        }
    }
    l.finish();
    (clamp_(l.da, 0.0, 1.0) * 255.0 + 0.5) as u8
}

/// Both kernels: the target, `pitch * height` BGRA8 words (padding 0).
pub fn render(f: &Frame) -> Vec<u32> {
    let mask = bin(f);
    let h = &f.header;
    let mut out = vec![0u32; f.target_words()];
    for y in 0..h.height {
        for x in 0..h.width {
            out[(y * h.pitch + x) as usize] = pixel(f, &mask, x, y);
        }
    }
    out
}
