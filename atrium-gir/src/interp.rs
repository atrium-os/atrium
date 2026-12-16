//! Reference interpreter for GIR.
//!
//! Runs a whole workgroup in lockstep: every instruction executes for all
//! active invocations before the next one starts, `if` arms run one after
//! the other under narrowed masks, and loops iterate until every invocation
//! has left. This is how a GPU runs the region tree, so the interpreter also
//! gives subgroup ops and barriers their real meaning once they are added.
//!
//! Memory accesses are bounds-checked: an out-of-range access is an error,
//! not undefined behaviour. Atomics and conflicting stores apply in
//! invocation order.

use crate::*;
use std::collections::HashMap;

/// An interpreter failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpError(pub String);

fn err<T>(s: String) -> Result<T, InterpError> {
    Err(InterpError(s))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Running,
    Returned,
    Broke,
    Continued,
}

type Lane = [u32; 4];

/// Storage buffers by (set, binding); the push-constant block under [`PUSH`].
pub type Buffers = HashMap<(u32, u32), Vec<u8>>;

/// Key of the push-constant block in [`Buffers`].
pub const PUSH: (u32, u32) = (u32::MAX, u32::MAX);

/// Software image data (RGBA32F texels in row-major order).
#[derive(Debug, Clone)]
pub struct ImageData {
    /// Width in texels.
    pub width: u32,
    /// Height in texels.
    pub height: u32,
    /// Depth (1 for 2D).
    pub depth: u32,
    /// Texels (`width * height * depth` entries of `[f32; 4]`).
    pub texels: Vec<[f32; 4]>,
}

/// Checked linear texel count for a 2D image (`width * height > 0`).
pub(crate) fn checked_image_len(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 {
        return None;
    }
    width.checked_mul(height).and_then(|n| usize::try_from(n).ok())
}

/// Clamps signed coordinate `c` to `[0, extent - 1]`, or returns `None` when `extent == 0`.
pub(crate) fn clamp_texel_coord(c: i32, extent: u32) -> Option<u32> {
    if extent == 0 {
        return None;
    }
    if c <= 0 {
        return Some(0);
    }
    let u = c as u32;
    Some(if u >= extent { extent - 1 } else { u })
}

impl ImageData {
    /// Create a 2D RGBA32F image.
    pub fn new_2d(width: u32, height: u32, texels: Vec<[f32; 4]>) -> Self {
        let expected = checked_image_len(width, height)
            .expect("ImageData::new_2d requires non-zero non-overflowing dimensions");
        assert_eq!(texels.len(), expected);
        Self { width, height, depth: 1, texels }
    }

    fn fetch(&self, x: i32, y: i32) -> [f32; 4] {
        let Some(cx) = clamp_texel_coord(x, self.width) else {
            return [0.0; 4];
        };
        let Some(cy) = clamp_texel_coord(y, self.height) else {
            return [0.0; 4];
        };
        let Some(idx) = (cy as usize).checked_mul(self.width as usize).and_then(|r| r.checked_add(cx as usize)) else {
            return [0.0; 4];
        };
        self.texels.get(idx).copied().unwrap_or([0.0; 4])
    }

    fn store(&mut self, x: i32, y: i32, val: [f32; 4]) {
        if x >= 0 && y >= 0 && (x as u32) < self.width && (y as u32) < self.height {
            if let Some(idx) = (y as usize).checked_mul(self.width as usize).and_then(|r| r.checked_add(x as usize)) {
                if let Some(slot) = self.texels.get_mut(idx) {
                    *slot = val;
                }
            }
        }
    }

    fn sample(&self, u: f32, v: f32, linear: bool, clamp_edge: bool) -> [f32; 4] {
        let wrap = |c: f32| if clamp_edge { c.clamp(0.0, 1.0) } else { c.rem_euclid(1.0) };
        let (u, v) = (wrap(u), wrap(v));
        if !linear {
            let x = (u * self.width as f32).floor() as i32;
            let y = (v * self.height as f32).floor() as i32;
            return self.fetch(x, y);
        }
        let fx = u * self.width as f32 - 0.5;
        let fy = v * self.height as f32 - 0.5;
        let x0 = fx.floor() as i32;
        let y0 = fy.floor() as i32;
        let tx = fx - x0 as f32;
        let ty = fy - y0 as f32;
        let c00 = self.fetch(x0, y0);
        let c10 = self.fetch(x0 + 1, y0);
        let c01 = self.fetch(x0, y0 + 1);
        let c11 = self.fetch(x0 + 1, y0 + 1);
        let mut out = [0.0f32; 4];
        for i in 0..4 {
            let a = c00[i] + (c10[i] - c00[i]) * tx;
            let b = c01[i] + (c11[i] - c01[i]) * tx;
            out[i] = a + (b - a) * ty;
        }
        out
    }
}

/// Software sampler parameters.
#[derive(Debug, Clone, Copy, Default)]
pub struct SamplerData {
    /// True for bilinear filtering, false for nearest.
    pub linear: bool,
    /// True for clamp-to-edge, false for repeat.
    pub clamp_edge: bool,
}

/// One triangle in a software acceleration structure for [`AccelData`].
#[derive(Debug, Clone, Copy)]
pub struct AccelTri {
    /// Triangle vertices in world space.
    pub v0: [f32; 3],
    /// Second vertex.
    pub v1: [f32; 3],
    /// Third vertex.
    pub v2: [f32; 3],
    /// Geometry index.
    pub geom_idx: u32,
    /// Primitive index.
    pub prim_idx: u32,
    /// Instance custom index.
    pub inst_custom_idx: u32,
    /// Instance id.
    pub inst_id: u32,
    /// Instance SBT offset.
    pub sbt_off: u32,
    /// Instance mask.
    pub mask: u8,
    /// Opaque geometry flag.
    pub opaque: bool,
}

/// Software acceleration structure (BLAS/TLAS triangle list).
#[derive(Debug, Clone, Default)]
pub struct AccelData {
    /// Triangles in world space.
    pub tris: Vec<AccelTri>,
}

/// All shader resources for [`run_with_resources`] and [`run_graphics_with_resources`].
#[derive(Debug, Clone, Default)]
pub struct Resources {
    /// Storage/uniform buffers and push constants.
    pub buffers: Buffers,
    /// Sampled and storage images by `(set, binding)`.
    pub images: HashMap<(u32, u32), ImageData>,
    /// Samplers by `(set, binding)`.
    pub samplers: HashMap<(u32, u32), SamplerData>,
    /// Acceleration structures by `(set, binding)`.
    pub accels: HashMap<(u32, u32), AccelData>,
    /// Buffer descriptor arrays by `(set, binding)`.
    pub buffer_arrays: HashMap<(u32, u32), Vec<Vec<u8>>>,
    /// Image descriptor arrays (`StorageImage` / `SampledImage`) by `(set, binding)`.
    pub image_arrays: HashMap<(u32, u32), Vec<ImageData>>,
    /// Sampler descriptor arrays by `(set, binding)`.
    pub sampler_arrays: HashMap<(u32, u32), Vec<SamplerData>>,
    /// Combined image+sampler descriptor arrays by `(set, binding)`.
    pub combined_image_arrays: HashMap<(u32, u32), Vec<(ImageData, SamplerData)>>,
}

#[derive(Debug, Clone, Default)]
struct RqHit {
    hit_type: u32,
    t: f32,
    bary: [f32; 2],
    geom_idx: u32,
    prim_idx: u32,
    inst_custom_idx: u32,
    inst_id: u32,
    sbt_off: u32,
    front_face: bool,
    opaque: bool,
}

#[derive(Debug, Clone, Default)]
struct RqState {
    accel: (u32, u32),
    ray_flags: u32,
    cull_mask: u32,
    origin: [f32; 3],
    t_min: f32,
    dir: [f32; 3],
    t_max: f32,
    next_tri: usize,
    proceeded: bool,
    committed: RqHit,
    candidate: RqHit,
}

fn ray_tri_intersect(
    orig: [f32; 3],
    dir: [f32; 3],
    t_min: f32,
    t_max: f32,
    tri: &AccelTri,
) -> Option<(f32, f32, f32, bool)> {
    let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let e1 = sub(tri.v1, tri.v0);
    let e2 = sub(tri.v2, tri.v0);
    let pvec = cross(dir, e2);
    let det = dot(e1, pvec);
    if det.abs() < 1e-8 {
        return None;
    }
    let inv_det = 1.0 / det;
    let tvec = sub(orig, tri.v0);
    let u = dot(tvec, pvec) * inv_det;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let qvec = cross(tvec, e1);
    let v = dot(dir, qvec) * inv_det;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = dot(e2, qvec) * inv_det;
    if t < t_min || t > t_max {
        return None;
    }
    Some((t, u, v, det > 0.0))
}

struct Wg<'a> {
    f: &'a Function,
    n: usize,
    wg_id: [u32; 3],
    groups: [u32; 3],
    vals: Vec<Vec<Lane>>,
    status: Vec<Status>,
    demoted: Vec<bool>,
    private: Vec<Vec<Vec<u8>>>,
    shared: Vec<u8>,
    buffers: &'a mut Buffers,
    images: &'a mut HashMap<(u32, u32), ImageData>,
    samplers: &'a HashMap<(u32, u32), SamplerData>,
    accels: &'a HashMap<(u32, u32), AccelData>,
    buffer_arrays: &'a mut HashMap<(u32, u32), Vec<Vec<u8>>>,
    image_arrays: &'a mut HashMap<(u32, u32), Vec<ImageData>>,
    sampler_arrays: &'a HashMap<(u32, u32), Vec<SamplerData>>,
    combined_image_arrays: &'a HashMap<(u32, u32), Vec<(ImageData, SamplerData)>>,
    ray_queries: Vec<HashMap<(u32, u32), RqState>>,
    /// Staged continue values for the innermost loop, per lane.
    cont: Vec<Vec<Option<Vec<Lane>>>>,
    /// Targets of `yield`, innermost last.
    yields: Vec<&'a [ValueId]>,
    /// (params, results) of loops, innermost last.
    loops: Vec<(&'a [ValueId], &'a [ValueId])>,
    /// Graphics: each invocation's stage inputs.
    gfx: &'a [Invocation],
    /// Graphics: each invocation's stage inputs as bytes, per input.
    input_mem: Vec<Vec<Vec<u8>>>,
    /// Graphics: each invocation's last export (flattened components).
    exports: Vec<Vec<u32>>,
    /// Monotonic tick counter for `Op::ReadClock`.
    clock_tick: u64,
}

/// One graphics invocation's inputs, for [`run_graphics`].
#[derive(Debug, Clone, Default)]
pub struct Invocation {
    /// `gl_VertexIndex`.
    pub vertex_index: u32,
    /// `gl_InstanceIndex`.
    pub instance_index: u32,
    /// `gl_BaseVertex`.
    pub base_vertex: u32,
    /// `gl_BaseInstance`.
    pub base_instance: u32,
    /// `gl_DrawIndex`.
    pub draw_index: u32,
    /// `gl_FragCoord`.
    pub frag_coord: [f32; 4],
    /// `gl_FrontFacing`.
    pub front_facing: bool,
    /// `gl_PrimitiveID`.
    pub primitive_id: u32,
    /// `gl_ViewIndex`.
    pub view_index: u32,
    /// Raw bits of each of [`Function::inputs`], per component.
    pub inputs: Vec<Vec<u32>>,
}

fn f(b: u32) -> f32 {
    f32::from_bits(b)
}
fn b(x: f32) -> u32 {
    x.to_bits()
}

pub(crate) fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = (bits >> 10) & 0x1f;
    let frac = (bits & 0x03ff) as u32;
    let out = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut m = frac;
            let mut e = 127u32 - 15 + 1;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 0x1f {
        sign | 0x7f80_0000 | (frac << 13)
    } else {
        sign | (((exp as u32) + (127 - 15)) << 23) | (frac << 13)
    };
    f32::from_bits(out)
}

pub(crate) fn f32_to_f16_bits(x: f32) -> u16 {
    let bits = x.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let abs = bits & 0x7fff_ffff;
    if abs >= 0x7f80_0000 {
        let frac = bits & 0x007f_ffff;
        return sign | if frac == 0 { 0x7c00 } else { 0x7e00 | ((frac >> 13) as u16) };
    }
    if abs >= 0x4780_0000 {
        return sign | 0x7c00;
    }
    if abs < 0x3880_0000 {
        if abs < 0x3300_0000 {
            return sign;
        }
        let exp = (abs >> 23) as i32;
        let mant = (abs & 0x007f_ffff) | 0x0080_0000;
        let shift = 113 - exp + 13;
        let half = (mant >> shift) as u16;
        let rem = mant & ((1u32 << shift) - 1);
        let mid = 1u32 << (shift - 1);
        let round = if rem > mid || (rem == mid && (half & 1) != 0) { 1 } else { 0 };
        return sign | (half + round);
    }
    let exp = ((abs >> 23) as i32 - 127 + 15) as u32;
    let mant = (abs & 0x007f_ffff) >> 13;
    let rem = abs & 0x1fff;
    let half = ((exp << 10) | mant) as u16;
    let round = if rem > 0x1000 || (rem == 0x1000 && (half & 1) != 0) { 1 } else { 0 };
    sign | (half + round)
}

fn lane_u64(l: Lane) -> u64 {
    (l[0] as u64) | ((l[1] as u64) << 32)
}

fn u64_lane(v: u64) -> Lane {
    [v as u32, (v >> 32) as u32, 0, 0]
}

/// Evaluate a 64-bit integer scalar op (`Un`, `Bin`, `Conv`).
pub(crate) fn eval64_typed(op: &Op, x: &[Lane], src_ty: Ty) -> Option<u64> {
    match op {
        Op::Un(o, _) => {
            let a = lane_u64(x[0]);
            Some(match o {
                UnOp::INeg => a.wrapping_neg(),
                UnOp::Not => !a,
                _ => return None,
            })
        }
        Op::Bin(o, _, _) => {
            let (a, c) = (lane_u64(x[0]), lane_u64(x[1]));
            Some(match o {
                BinOp::IAdd => a.wrapping_add(c),
                BinOp::ISub => a.wrapping_sub(c),
                BinOp::IMul => a.wrapping_mul(c),
                BinOp::UDiv => if c == 0 { u64::MAX } else { a / c },
                BinOp::SDiv => if c == 0 { u64::MAX } else { (a as i64).wrapping_div(c as i64) as u64 },
                BinOp::UMod => if c == 0 { u64::MAX } else { a % c },
                BinOp::SRem => if c == 0 { u64::MAX } else { (a as i64).wrapping_rem(c as i64) as u64 },
                BinOp::And => a & c,
                BinOp::Or => a | c,
                BinOp::Xor => a ^ c,
                BinOp::Shl => a.wrapping_shl((c & 63) as u32),
                BinOp::LShr => a.wrapping_shr((c & 63) as u32),
                BinOp::AShr => ((a as i64).wrapping_shr((c & 63) as u32)) as u64,
                _ => return None,
            })
        }
        Op::Conv(ConvOp::I32ToI64S, _) => Some((x[0][0] as i32 as i64) as u64),
        Op::Conv(ConvOp::I32ToI64U, _) => Some(x[0][0] as u64),
        Op::Conv(ConvOp::SExt, _) => Some(match src_ty {
            Ty::I8 => (x[0][0] as u8 as i8 as i64) as u64,
            Ty::I16 => (x[0][0] as u16 as i16 as i64) as u64,
            Ty::I32 => (x[0][0] as i32 as i64) as u64,
            _ => lane_u64(x[0]),
        }),
        Op::Conv(ConvOp::ZExt, _) => Some(match src_ty {
            Ty::I8 => (x[0][0] & 0xff) as u64,
            Ty::I16 => (x[0][0] & 0xffff) as u64,
            Ty::I32 => x[0][0] as u64,
            _ => lane_u64(x[0]),
        }),
        _ => None,
    }
}

/// Evaluate a 32-bit/sub-32-bit/bool result op whose operands include `i64` (e.g. 64-bit Cmp, `I64ToI32`, `Trunc`, or `i8/i16/i32` shifted by `i64`).
pub(crate) fn eval_mixed32_typed(op: &Op, x: &[Lane], dst_ty: Ty) -> Option<u32> {
    match op {
        Op::Bin(o @ (BinOp::Shl | BinOp::LShr | BinOp::AShr), _, _) => {
            let m = int_mask(dst_ty);
            let sm = shift_mask(dst_ty);
            let a = x[0][0];
            let sh = x[1][0] & sm;
            let r = match o {
                BinOp::Shl => a.wrapping_shl(sh) & m,
                BinOp::LShr => (a & m).wrapping_shr(sh),
                BinOp::AShr => ((sext_i32(a, dst_ty).wrapping_shr(sh)) as u32) & m,
                _ => unreachable!(),
            };
            Some(r)
        }
        Op::Cmp(o, _, _) => {
            let (a, c) = (lane_u64(x[0]), lane_u64(x[1]));
            let r = match o {
                CmpOp::IEq => a == c,
                CmpOp::INe => a != c,
                CmpOp::ULt => a < c,
                CmpOp::ULe => a <= c,
                CmpOp::SLt => (a as i64) < (c as i64),
                CmpOp::SLe => (a as i64) <= (c as i64),
                _ => return None,
            };
            Some(r as u32)
        }
        Op::Conv(ConvOp::I64ToI32, _) => Some(x[0][0]),
        Op::Conv(ConvOp::Trunc, _) => Some(x[0][0] & int_mask(dst_ty)),
        _ => None,
    }
}

fn int_mask(ty: Ty) -> u32 {
    match ty {
        Ty::I8 => 0xff,
        Ty::I16 => 0xffff,
        _ => 0xffff_ffff,
    }
}

fn sext_i32(bits: u32, ty: Ty) -> i32 {
    match ty {
        Ty::I8 => bits as u8 as i8 as i32,
        Ty::I16 => bits as u16 as i16 as i32,
        _ => bits as i32,
    }
}

fn shift_mask(ty: Ty) -> u32 {
    match ty {
        Ty::I8 => 7,
        Ty::I16 => 15,
        _ => 31,
    }
}

pub(crate) fn eval_int_dot(
    kind: IntDotKind,
    packed: bool,
    a_ty: Ty,
    res_ty: Ty,
    a: Lane,
    b: Lane,
    acc: Option<Lane>,
) -> Lane {
    let mut dot: i128 = 0;
    if packed {
        for k in 0..4 {
            let ba = ((a[0] >> (8 * k)) & 0xff) as u8;
            let bb = ((b[0] >> (8 * k)) & 0xff) as u8;
            let pa = match kind {
                IntDotKind::Signed | IntDotKind::SignedUnsigned => ba as i8 as i128,
                IntDotKind::Unsigned => ba as i128,
            };
            let pb = match kind {
                IntDotKind::Signed => bb as i8 as i128,
                IntDotKind::Unsigned | IntDotKind::SignedUnsigned => bb as i128,
            };
            dot += pa * pb;
        }
    } else {
        let s = a_ty.scalar();
        let n = a_ty.comps();
        for k in 0..n {
            let va = a[k];
            let vb = b[k];
            let pa = match (kind, s) {
                (IntDotKind::Unsigned, Scalar::I8) => (va & 0xff) as i128,
                (IntDotKind::Unsigned, Scalar::I16) => (va & 0xffff) as i128,
                (IntDotKind::Unsigned, _) => va as i128,
                (_, Scalar::I8) => va as u8 as i8 as i128,
                (_, Scalar::I16) => va as u16 as i16 as i128,
                (_, _) => va as i32 as i128,
            };
            let pb = match (kind, s) {
                (IntDotKind::Signed, Scalar::I8) => vb as u8 as i8 as i128,
                (IntDotKind::Signed, Scalar::I16) => vb as u16 as i16 as i128,
                (IntDotKind::Signed, _) => vb as i32 as i128,
                (_, Scalar::I8) => (vb & 0xff) as i128,
                (_, Scalar::I16) => (vb & 0xffff) as i128,
                (_, _) => vb as i128,
            };
            dot += pa * pb;
        }
    }
    let val: i128 = if let Some(acc_lane) = acc {
        let acc_v: i128 = match (kind, res_ty) {
            (IntDotKind::Unsigned, Ty::I8) => (acc_lane[0] & 0xff) as i128,
            (IntDotKind::Unsigned, Ty::I16) => (acc_lane[0] & 0xffff) as i128,
            (IntDotKind::Unsigned, Ty::I32) => acc_lane[0] as i128,
            (IntDotKind::Unsigned, Ty::I64) => lane_u64(acc_lane) as i128,
            (_, Ty::I8) => acc_lane[0] as u8 as i8 as i128,
            (_, Ty::I16) => acc_lane[0] as u16 as i16 as i128,
            (_, Ty::I32) => acc_lane[0] as i32 as i128,
            (_, Ty::I64) => lane_u64(acc_lane) as i64 as i128,
            _ => unreachable!(),
        };
        let sum = dot + acc_v;
        match (kind, res_ty) {
            (IntDotKind::Unsigned, Ty::I8) => sum.clamp(0, u8::MAX as i128),
            (IntDotKind::Unsigned, Ty::I16) => sum.clamp(0, u16::MAX as i128),
            (IntDotKind::Unsigned, Ty::I32) => sum.clamp(0, u32::MAX as i128),
            (IntDotKind::Unsigned, Ty::I64) => sum.clamp(0, u64::MAX as i128),
            (_, Ty::I8) => sum.clamp(i8::MIN as i128, i8::MAX as i128),
            (_, Ty::I16) => sum.clamp(i16::MIN as i128, i16::MAX as i128),
            (_, Ty::I32) => sum.clamp(i32::MIN as i128, i32::MAX as i128),
            (_, Ty::I64) => sum.clamp(i64::MIN as i128, i64::MAX as i128),
            _ => unreachable!(),
        }
    } else {
        dot
    };
    match res_ty {
        Ty::I8 => [(val as u8) as u32, 0, 0, 0],
        Ty::I16 => [(val as u16) as u32, 0, 0, 0],
        Ty::I32 => [val as u32, 0, 0, 0],
        Ty::I64 => u64_lane(val as u64),
        _ => unreachable!(),
    }
}

fn bitcast_lane(src: Lane, src_ty: Ty, dst_ty: Ty) -> Lane {
    if src_ty.comps() == dst_ty.comps() && src_ty.scalar().bytes() == dst_ty.scalar().bytes() {
        return src;
    }
    let mut bytes = [0u8; 16];
    let sb = src_ty.scalar().bytes() as usize;
    for i in 0..src_ty.comps() {
        let v: u64 = if sb == 8 { lane_u64(src) } else { src[i] as u64 };
        let le = v.to_le_bytes();
        bytes[i * sb..(i + 1) * sb].copy_from_slice(&le[..sb]);
    }
    let db = dst_ty.scalar().bytes() as usize;
    if db == 8 {
        return u64_lane(u64::from_le_bytes(bytes[..8].try_into().unwrap()));
    }
    let mut out = [0u32; 4];
    for i in 0..dst_ty.comps() {
        let mut buf = [0u8; 4];
        buf[..db].copy_from_slice(&bytes[i * db..(i + 1) * db]);
        out[i] = u32::from_le_bytes(buf);
    }
    out
}

/// Evaluate a scalar arithmetic op (`Un`, `Bin`, `Fma`, `Cmp`, `Conv`) on
/// operand bits `x`. `src_ty` and `dst_ty` give operand / result scalar widths.
/// Shared by the interpreter and constant folding so the two can never disagree.
pub(crate) fn eval(op: &Op, x: &[u32], src_ty: Ty, dst_ty: Ty) -> Option<u32> {
    let is_bool = dst_ty == Ty::BOOL;
    let m = int_mask(dst_ty);
    let r: Option<Lane> = match op {
                Op::Un(o, _) => {
                    let a = x[0];
                    let r = match o {
                        UnOp::INeg => a.wrapping_neg() & m,
                        UnOp::Not => if is_bool { (a == 0) as u32 } else { (!a) & m },
                        UnOp::FNeg => a ^ 0x8000_0000,
                        UnOp::FAbs => a & 0x7fff_ffff,
                        UnOp::FSqrt => b(f(a).sqrt()),
                        UnOp::FFloor => b(f(a).floor()),
                        UnOp::FCeil => b(f(a).ceil()),
                        UnOp::FTrunc => b(f(a).trunc()),
                        UnOp::Clz => a.leading_zeros(),
                        UnOp::BitReverse => a.reverse_bits(),
                    };
                    Some([r, 0, 0, 0])
                }
                Op::Bin(o, _, _) => {
                    let (a, c) = (x[0], x[1]);
                    let sm = shift_mask(dst_ty);
                    let r = match o {
                        BinOp::IAdd => a.wrapping_add(c) & m,
                        BinOp::ISub => a.wrapping_sub(c) & m,
                        BinOp::IMul => a.wrapping_mul(c) & m,
                        BinOp::UDiv => {
                            let (ua, uc) = (a & m, c & m);
                            if uc == 0 { m } else { ua / uc }
                        }
                        BinOp::SDiv => {
                            let (sa, sc) = (sext_i32(a, dst_ty), sext_i32(c, dst_ty));
                            if sc == 0 { m } else { (sa.wrapping_div(sc) as u32) & m }
                        }
                        BinOp::UMod => {
                            let (ua, uc) = (a & m, c & m);
                            if uc == 0 { m } else { ua % uc }
                        }
                        BinOp::SRem => {
                            let (sa, sc) = (sext_i32(a, dst_ty), sext_i32(c, dst_ty));
                            if sc == 0 { m } else { (sa.wrapping_rem(sc) as u32) & m }
                        }
                        BinOp::And => (a & c) & m,
                        BinOp::Or => (a | c) & m,
                        BinOp::Xor => (a ^ c) & m,
                        BinOp::Shl => a.wrapping_shl(c & sm) & m,
                        BinOp::LShr => (a & m).wrapping_shr(c & sm),
                        BinOp::AShr => ((sext_i32(a, dst_ty).wrapping_shr(c & sm)) as u32) & m,
                        BinOp::FAdd => b(f(a) + f(c)),
                        BinOp::FSub => b(f(a) - f(c)),
                        BinOp::FMul => b(f(a) * f(c)),
                        BinOp::FDiv => b(f(a) / f(c)),
                        BinOp::FMin => b(f(a).min(f(c))),
                        BinOp::FMax => b(f(a).max(f(c))),
                    };
                    Some([r, 0, 0, 0])
                }
                Op::Fma(..) => Some([b(f(x[0]).mul_add(f(x[1]), f(x[2]))), 0, 0, 0]),
                Op::Cmp(o, _, _) => {
                    let (a, c) = (x[0], x[1]);
                    let sm_src = int_mask(src_ty);
                    let (x, y) = (f(a), f(c));
                    let un = x.is_nan() || y.is_nan();
                    let r = match o {
                        CmpOp::IEq => (a & sm_src) == (c & sm_src),
                        CmpOp::INe => (a & sm_src) != (c & sm_src),
                        CmpOp::ULt => (a & sm_src) < (c & sm_src),
                        CmpOp::ULe => (a & sm_src) <= (c & sm_src),
                        CmpOp::SLt => sext_i32(a, src_ty) < sext_i32(c, src_ty),
                        CmpOp::SLe => sext_i32(a, src_ty) <= sext_i32(c, src_ty),
                        CmpOp::FOEq => x == y,
                        CmpOp::FONe => !un && x != y,
                        CmpOp::FOLt => x < y,
                        CmpOp::FOLe => x <= y,
                        CmpOp::FUEq => un || x == y,
                        CmpOp::FUNe => x != y,
                        CmpOp::FULt => un || x < y,
                        CmpOp::FULe => un || x <= y,
                    };
                    Some([r as u32, 0, 0, 0])
                }
                Op::Conv(o, _) => {
                    let a = x[0];
                    let r = match o {
                        ConvOp::SToF => b(a as i32 as f32),
                        ConvOp::UToF => b(a as f32),
                        ConvOp::FToS => f(a) as i32 as u32,
                        ConvOp::FToU => f(a) as u32,
                        ConvOp::BoolToI => (a != 0) as u32,
                        ConvOp::F16ToF32 => b(f16_bits_to_f32(a as u16)),
                        ConvOp::F32ToF16 => f32_to_f16_bits(f(a)) as u32,
                        ConvOp::SExt => (sext_i32(a, src_ty) as u32) & m,
                        ConvOp::ZExt => (a & int_mask(src_ty)) & m,
                        ConvOp::Trunc => a & m,
                        ConvOp::I32ToI64S | ConvOp::I32ToI64U | ConvOp::I64ToI32 => return None,
                    };
                    Some([r, 0, 0, 0])
                }
        _ => None,
    };
    r.map(|l| l[0])
}

impl<'a> Wg<'a> {
    fn get(&self, v: ValueId, l: usize) -> Lane {
        self.vals[v.0 as usize][l]
    }
    fn s(&self, v: ValueId, l: usize) -> u32 {
        self.vals[v.0 as usize][l][0]
    }
    fn set(&mut self, v: ValueId, l: usize, x: Lane) {
        self.vals[v.0 as usize][l] = x;
    }

    fn local_id(&self, l: usize) -> [u32; 3] {
        let [x, y, _] = self.f.local_size;
        let l = l as u32;
        [l % x, (l / x) % y, l / (x * y)]
    }

    fn mem(&mut self, s: Space, l: usize) -> Result<&mut Vec<u8>, InterpError> {
        Ok(match s {
            Space::Buffer { set, binding } => match self.buffers.get_mut(&(set, binding)) {
                Some(b) => b,
                None => return err(format!("buffer ({set}, {binding}) not bound")),
            },
            Space::Push => match self.buffers.get_mut(&PUSH) {
                Some(b) => b,
                None => return err("push constants not bound".into()),
            },
            Space::Private(i) => match self.private[l].get_mut(i as usize) {
                Some(p) => p,
                None => return err(format!("private variable {i} out of range")),
            },
            Space::Workgroup => &mut self.shared,
            Space::Input(i) => match self.input_mem.get_mut(l).and_then(|m| m.get_mut(i as usize)) {
                Some(m) => m,
                None => return err(format!("input {i} not supplied")),
            },
            Space::RayPayload(_) | Space::HitAttribute(_) | Space::CallableData(_) | Space::ShaderRecordBuffer => {
                return err(format!("unsupported space {s:?} in interpreter"));
            }
            Space::PhysicalGlobal => {
                return err("unsupported space PhysicalGlobal in interpreter".into());
            }
        })
    }

    fn load_ty(&mut self, s: Space, off: u32, ty: Ty, l: usize) -> Result<Lane, InterpError> {
        let elem_bytes = ty.scalar().bytes();
        if elem_bytes < 4 {
            let comps = ty.comps();
            let total = elem_bytes as usize * comps;
            let m = self.mem(s, l)?;
            let end = off as usize + total;
            if (elem_bytes == 2 && off % 2 != 0) || end > m.len() {
                return err(format!("load of {total} bytes at {off} out of range in {s:?} (size {})", m.len()));
            }
            let mut out = [0u32; 4];
            for i in 0..comps {
                let o = off as usize + i * elem_bytes as usize;
                out[i] = if elem_bytes == 1 {
                    m[o] as u32
                } else {
                    u16::from_le_bytes(m[o..o + 2].try_into().unwrap()) as u32
                };
            }
            return Ok(out);
        }
        let words = (ty.bytes() / 4) as usize;
        self.load(s, off, words, l)
    }

    fn store_ty(&mut self, s: Space, off: u32, ty: Ty, x: Lane, l: usize) -> Result<(), InterpError> {
        let elem_bytes = ty.scalar().bytes();
        if elem_bytes < 4 {
            let comps = ty.comps();
            let total = elem_bytes as usize * comps;
            let m = self.mem(s, l)?;
            let end = off as usize + total;
            if (elem_bytes == 2 && off % 2 != 0) || end > m.len() {
                return err(format!("store of {total} bytes at {off} out of range in {s:?} (size {})", m.len()));
            }
            for i in 0..comps {
                let o = off as usize + i * elem_bytes as usize;
                if elem_bytes == 1 {
                    m[o] = x[i] as u8;
                } else {
                    m[o..o + 2].copy_from_slice(&(x[i] as u16).to_le_bytes());
                }
            }
            return Ok(());
        }
        let words = (ty.bytes() / 4) as usize;
        self.store(s, off, words, x, l)
    }

    fn load(&mut self, s: Space, off: u32, comps: usize, l: usize) -> Result<Lane, InterpError> {
        let m = self.mem(s, l)?;
        let end = off as usize + 4 * comps;
        if off % 4 != 0 || end > m.len() {
            return err(format!("load of {} bytes at {off} out of range in {s:?} (size {})", 4 * comps, m.len()));
        }
        let mut x = [0u32; 4];
        for (i, c) in x.iter_mut().enumerate().take(comps) {
            let o = off as usize + 4 * i;
            *c = u32::from_le_bytes(m[o..o + 4].try_into().unwrap());
        }
        Ok(x)
    }

    fn store(&mut self, s: Space, off: u32, comps: usize, x: Lane, l: usize) -> Result<(), InterpError> {
        let m = self.mem(s, l)?;
        let end = off as usize + 4 * comps;
        if off % 4 != 0 || end > m.len() {
            return err(format!("store of {} bytes at {off} out of range in {s:?} (size {})", 4 * comps, m.len()));
        }
        for (i, c) in x.iter().enumerate().take(comps) {
            let o = off as usize + 4 * i;
            m[o..o + 4].copy_from_slice(&c.to_le_bytes());
        }
        Ok(())
    }

    fn eff(&self, mask: &[bool]) -> Vec<bool> {
        mask.iter().zip(&self.status).map(|(m, s)| *m && *s == Status::Running).collect()
    }

    /// A subgroup op: all active invocations of each subgroup at once.
    fn subgroup(&mut self, o: SubgroupOp, args: &[ValueId], r: ValueId, mask: &[bool]) {
        if args.first().is_some_and(|a0| self.f.ty(*a0) == Ty::I64) {
            self.subgroup_i64(o, args, r, mask);
            return;
        }
        let sz = SUBGROUP_SIZE as usize;
        for base in (0..self.n).step_by(sz) {
            let end = (base + sz).min(self.n);
            let act: Vec<usize> = (base..end).filter(|&l| mask[l]).collect();
            let Some(&first) = act.first() else { continue };
            let a = |w: &Self, k: usize, l: usize| w.s(args[k], l);
            // Value of args[0] at subgroup lane `src` (0 when that lane is
            // inactive or out of range: undefined in SPIR-V).
            let at = |w: &Self, src: i64| -> u32 {
                if src < 0 || src >= sz as i64 {
                    return 0;
                }
                let l = base + src as usize;
                if l < end && mask[l] { w.s(args[0], l) } else { 0 }
            };
            let mut out: Vec<(usize, u32)> = vec![];
            match o {
                SubgroupOp::Elect => out.extend(act.iter().map(|&l| (l, (l == first) as u32))),
                SubgroupOp::All | SubgroupOp::Any | SubgroupOp::AllEqual => {
                    let v = match o {
                        SubgroupOp::All => act.iter().all(|&l| a(self, 0, l) != 0),
                        SubgroupOp::Any => act.iter().any(|&l| a(self, 0, l) != 0),
                        _ => act.iter().all(|&l| a(self, 0, l) == a(self, 0, first)),
                    };
                    out.extend(act.iter().map(|&l| (l, v as u32)));
                }
                SubgroupOp::Ballot => {
                    let m = act.iter().filter(|&&l| a(self, 0, l) != 0).fold(0u32, |m, &l| m | 1 << (l - base));
                    out.extend(act.iter().map(|&l| (l, m)));
                }
                SubgroupOp::BroadcastFirst => {
                    let v = a(self, 0, first);
                    out.extend(act.iter().map(|&l| (l, v)));
                }
                SubgroupOp::Broadcast | SubgroupOp::Shuffle | SubgroupOp::ShuffleXor | SubgroupOp::ShuffleUp | SubgroupOp::ShuffleDown => {
                    for &l in &act {
                        let me = (l - base) as i64;
                        let k = a(self, 1, l) as i64;
                        let src = match o {
                            SubgroupOp::Broadcast | SubgroupOp::Shuffle => k,
                            SubgroupOp::ShuffleXor => me ^ k,
                            SubgroupOp::ShuffleUp => me - k,
                            _ => me + k,
                        };
                        out.push((l, at(self, src)));
                    }
                }
                SubgroupOp::Rotate => {
                    let cs = args.get(2).map(|id| self.s(*id, first) as usize).unwrap_or(sz).clamp(1, sz);
                    for &l in &act {
                        let me = l - base;
                        let delta = a(self, 1, l) as usize;
                        let src = (me / cs) * cs + (me % cs + delta) % cs;
                        out.push((l, at(self, src as i64)));
                    }
                }
                SubgroupOp::Reduce(g) | SubgroupOp::InclusiveScan(g) | SubgroupOp::ExclusiveScan(g) => {
                    let mut acc = g.identity();
                    let mut pre = vec![];
                    for &l in &act {
                        let before = acc;
                        acc = g.apply(acc, a(self, 0, l));
                        pre.push((l, if matches!(o, SubgroupOp::ExclusiveScan(_)) { before } else { acc }));
                    }
                    if matches!(o, SubgroupOp::Reduce(_)) {
                        out.extend(act.iter().map(|&l| (l, acc)));
                    } else {
                        out = pre;
                    }
                }
            }
            for (l, v) in out {
                self.set(r, l, [v, 0, 0, 0]);
            }
        }
    }

    fn subgroup_i64(&mut self, o: SubgroupOp, args: &[ValueId], r: ValueId, mask: &[bool]) {
        let sz = SUBGROUP_SIZE as usize;
        let get64 = |w: &Self, id: ValueId, l: usize| -> u64 {
            let lane = w.get(id, l);
            (lane[0] as u64) | ((lane[1] as u64) << 32)
        };
        let identity64 = |g: GroupArith| -> u64 {
            match g {
                GroupArith::IAdd | GroupArith::UMax | GroupArith::Or | GroupArith::Xor => 0,
                GroupArith::IMul => 1,
                GroupArith::SMin => i64::MAX as u64,
                GroupArith::UMin | GroupArith::And => u64::MAX,
                GroupArith::SMax => i64::MIN as u64,
                _ => 0,
            }
        };
        let apply64 = |g: GroupArith, a: u64, b: u64| -> u64 {
            match g {
                GroupArith::IAdd => a.wrapping_add(b),
                GroupArith::IMul => a.wrapping_mul(b),
                GroupArith::SMin => (a as i64).min(b as i64) as u64,
                GroupArith::UMin => a.min(b),
                GroupArith::SMax => (a as i64).max(b as i64) as u64,
                GroupArith::UMax => a.max(b),
                GroupArith::And => a & b,
                GroupArith::Or => a | b,
                GroupArith::Xor => a ^ b,
                _ => a,
            }
        };
        for base in (0..self.n).step_by(sz) {
            let end = (base + sz).min(self.n);
            let act: Vec<usize> = (base..end).filter(|&l| mask[l]).collect();
            let Some(&first) = act.first() else { continue };
            let at = |w: &Self, src: i64| -> u64 {
                if src < 0 || src >= sz as i64 {
                    return 0;
                }
                let l = base + src as usize;
                if l < end && mask[l] { get64(w, args[0], l) } else { 0 }
            };
            if o == SubgroupOp::AllEqual {
                let first_v = get64(self, args[0], first);
                let eq = act.iter().all(|&l| get64(self, args[0], l) == first_v) as u32;
                for &l in &act {
                    self.set(r, l, [eq, 0, 0, 0]);
                }
                continue;
            }
            let mut out: Vec<(usize, u64)> = vec![];
            match o {
                SubgroupOp::BroadcastFirst => {
                    let v = get64(self, args[0], first);
                    out.extend(act.iter().map(|&l| (l, v)));
                }
                SubgroupOp::Broadcast | SubgroupOp::Shuffle | SubgroupOp::ShuffleXor | SubgroupOp::ShuffleUp | SubgroupOp::ShuffleDown => {
                    for &l in &act {
                        let me = (l - base) as i64;
                        let k = self.s(args[1], l) as i64;
                        let src = match o {
                            SubgroupOp::Broadcast | SubgroupOp::Shuffle => k,
                            SubgroupOp::ShuffleXor => me ^ k,
                            SubgroupOp::ShuffleUp => me - k,
                            _ => me + k,
                        };
                        out.push((l, at(self, src)));
                    }
                }
                SubgroupOp::Rotate => {
                    let cs = args.get(2).map(|id| self.s(*id, first) as usize).unwrap_or(sz).clamp(1, sz);
                    for &l in &act {
                        let me = l - base;
                        let delta = self.s(args[1], l) as usize;
                        let src = (me / cs) * cs + (me % cs + delta) % cs;
                        out.push((l, at(self, src as i64)));
                    }
                }
                SubgroupOp::Reduce(g) | SubgroupOp::InclusiveScan(g) | SubgroupOp::ExclusiveScan(g) => {
                    let mut acc = identity64(g);
                    let mut pre = vec![];
                    for &l in &act {
                        let before = acc;
                        acc = apply64(g, acc, get64(self, args[0], l));
                        pre.push((l, if matches!(o, SubgroupOp::ExclusiveScan(_)) { before } else { acc }));
                    }
                    if matches!(o, SubgroupOp::Reduce(_)) {
                        out.extend(act.iter().map(|&l| (l, acc)));
                    } else {
                        out = pre;
                    }
                }
                _ => {}
            }
            for (l, v) in out {
                self.set(r, l, [v as u32, (v >> 32) as u32, 0, 0]);
            }
        }
    }

    fn inst(&mut self, inst: &'a Inst, mask: &[bool]) -> Result<(), InterpError> {
        if let (Op::Subgroup(o, args), Some(r)) = (&inst.op, inst.result) {
            self.subgroup(*o, args, r, mask);
            return Ok(());
        }
        if let (Op::Deriv(d, a), Some(r)) = (&inst.op, inst.result) {
            for l in 0..self.n {
                if !mask[l] {
                    continue;
                }
                let q = l & !3;
                let lane_val = |idx: usize| -> f32 {
                    if idx < self.n {
                        f(self.s(*a, idx))
                    } else {
                        f(self.s(*a, l))
                    }
                };
                let dx = lane_val(q | 1) - lane_val(q & !1);
                let dy = lane_val(q | 2) - lane_val(q & !2);
                let out = match d {
                    DerivOp::DPdx => dx,
                    DerivOp::DPdy => dy,
                    DerivOp::Fwidth => dx.abs() + dy.abs(),
                };
                self.set(r, l, [b(out), 0, 0, 0]);
            }
            return Ok(());
        }
        let lanes: Vec<usize> = (0..self.n).filter(|&l| mask[l]).collect();
        let fty = self.f;
        for &l in &lanes {
            let s1 = |w: &Self, v: ValueId| w.s(v, l);
            let x: Option<Lane> = match &inst.op {
                Op::Const(c) => Some([*c, 0, 0, 0]),
                Op::ConstI64(c) => Some(u64_lane(*c)),
                Op::Un(..) | Op::Bin(..) | Op::Fma(..) | Op::Cmp(..) | Op::Conv(..) => {
                    let res_ty = fty.ty(inst.result.unwrap());
                    let ops = inst.op.operands();
                    let src_ty = ops.first().map(|v| fty.ty(*v)).unwrap_or(res_ty);
                    if res_ty == Ty::I64 {
                        let lanes: Vec<Lane> = ops.iter().map(|v| self.get(*v, l)).collect();
                        Some(u64_lane(eval64_typed(&inst.op, &lanes, src_ty).unwrap()))
                    } else if ops.iter().any(|v| fty.ty(*v) == Ty::I64) {
                        let lanes: Vec<Lane> = ops.iter().map(|v| self.get(*v, l)).collect();
                        Some([eval_mixed32_typed(&inst.op, &lanes, res_ty).unwrap(), 0, 0, 0])
                    } else {
                        let args: Vec<u32> = ops.iter().map(|v| s1(self, *v)).collect();
                        Some([eval(&inst.op, &args, src_ty, res_ty).unwrap(), 0, 0, 0])
                    }
                }
                Op::IntDot { kind, a, b, acc, packed } => {
                    let res_ty = fty.ty(inst.result.unwrap());
                    let a_ty = fty.ty(*a);
                    let la = self.get(*a, l);
                    let lb = self.get(*b, l);
                    let lc = acc.map(|c| self.get(c, l));
                    Some(eval_int_dot(*kind, *packed, a_ty, res_ty, la, lb, lc))
                }
                Op::Select(c, t, e) => Some(if s1(self, *c) != 0 { self.get(*t, l) } else { self.get(*e, l) }),
                Op::Bitcast(a) => Some(bitcast_lane(self.get(*a, l), fty.ty(*a), fty.ty(inst.result.unwrap()))),
                Op::Construct(v) => {
                    let mut x = [0; 4];
                    for (i, c) in v.iter().enumerate() {
                        x[i] = s1(self, *c);
                    }
                    Some(x)
                }
                Op::Extract(a, i) => Some([self.get(*a, l)[*i as usize], 0, 0, 0]),
                Op::Builtin(k) => {
                    let lid = self.local_id(l);
                    let ls = self.f.local_size;
                    Some(match k {
                        Builtin::LocalId => [lid[0], lid[1], lid[2], 0],
                        Builtin::WorkgroupId => [self.wg_id[0], self.wg_id[1], self.wg_id[2], 0],
                        Builtin::NumWorkgroups => [self.groups[0], self.groups[1], self.groups[2], 0],
                        Builtin::GlobalId => {
                            let g = |i: usize| self.wg_id[i] * ls[i] + lid[i];
                            [g(0), g(1), g(2), 0]
                        }
                        Builtin::LocalIndex => [l as u32, 0, 0, 0],
                        Builtin::SubgroupSize => [SUBGROUP_SIZE, 0, 0, 0],
                        Builtin::SubgroupLocalId => [l as u32 % SUBGROUP_SIZE, 0, 0, 0],
                        Builtin::SubgroupId => [l as u32 / SUBGROUP_SIZE, 0, 0, 0],
                        Builtin::NumSubgroups => [(self.n as u32).div_ceil(SUBGROUP_SIZE), 0, 0, 0],
                        Builtin::HelperInvocation => [0, 0, 0, 0],
                        Builtin::VertexIndex | Builtin::InstanceIndex | Builtin::BaseVertex | Builtin::BaseInstance
                        | Builtin::DrawIndex | Builtin::FragCoord | Builtin::FrontFacing | Builtin::PrimitiveId
                        | Builtin::ViewIndex => {
                            let Some(g) = self.gfx.get(l) else { return err(format!("{k:?} outside a graphics stage")) };
                            match k {
                                Builtin::VertexIndex => [g.vertex_index, 0, 0, 0],
                                Builtin::InstanceIndex => [g.instance_index, 0, 0, 0],
                                Builtin::BaseVertex => [g.base_vertex, 0, 0, 0],
                                Builtin::BaseInstance => [g.base_instance, 0, 0, 0],
                                Builtin::DrawIndex => [g.draw_index, 0, 0, 0],
                                Builtin::FragCoord => g.frag_coord.map(f32::to_bits),
                                Builtin::FrontFacing => [g.front_facing as u32, 0, 0, 0],
                                Builtin::ViewIndex => [g.view_index, 0, 0, 0],
                                _ => [g.primitive_id, 0, 0, 0],
                            }
                        }
                        Builtin::LaunchId => {
                            let lid = self.local_id(l);
                            let ls = self.f.local_size;
                            [self.wg_id[0] * ls[0] + lid[0], self.wg_id[1] * ls[1] + lid[1], self.wg_id[2] * ls[2] + lid[2], 0]
                        }
                        Builtin::LaunchSize => {
                            let ls = self.f.local_size;
                            [self.groups[0] * ls[0], self.groups[1] * ls[1], self.groups[2] * ls[2], 0]
                        }
                        _ => return err(format!("{k:?} unsupported in interpreter")),
                    })
                }
                Op::Load(s, o) => {
                    let ty = fty.ty(inst.result.unwrap());
                    let off = s1(self, *o);
                    Some(self.load_ty(*s, off, ty, l)?)
                }
                Op::Store(s, o, v) => {
                    if self.demoted[l] && !matches!(s, Space::Private(_)) {
                        None
                    } else {
                        let ty = fty.ty(*v);
                        let (off, x) = (s1(self, *o), self.get(*v, l));
                        self.store_ty(*s, off, ty, x, l)?;
                        None
                    }
                }
                Op::Atomic(o, s, off, v) => {
                    if self.demoted[l] && !matches!(s, Space::Private(_)) {
                        Some([0; 4])
                    } else if fty.ty(*v) == Ty::I64 {
                        let off = s1(self, *off);
                        let v = lane_u64(self.get(*v, l));
                        let old = lane_u64(self.load(*s, off, 2, l)?);
                        let new = match o {
                            AtomicOp::Add => old.wrapping_add(v),
                            AtomicOp::And => old & v,
                            AtomicOp::Or => old | v,
                            AtomicOp::Xor => old ^ v,
                            AtomicOp::SMin => (old as i64).min(v as i64) as u64,
                            AtomicOp::SMax => (old as i64).max(v as i64) as u64,
                            AtomicOp::UMin => old.min(v),
                            AtomicOp::UMax => old.max(v),
                            AtomicOp::Exchange => v,
                            AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax => unreachable!("float atomics are 32-bit"),
                        };
                        self.store(*s, off, 2, u64_lane(new), l)?;
                        Some(u64_lane(old))
                    } else {
                        let (off, v) = (s1(self, *off), s1(self, *v));
                        let old = self.load(*s, off, 1, l)?[0];
                        let new = match o {
                            AtomicOp::Add => old.wrapping_add(v),
                            AtomicOp::And => old & v,
                            AtomicOp::Or => old | v,
                            AtomicOp::Xor => old ^ v,
                            AtomicOp::SMin => (old as i32).min(v as i32) as u32,
                            AtomicOp::SMax => (old as i32).max(v as i32) as u32,
                            AtomicOp::UMin => old.min(v),
                            AtomicOp::UMax => old.max(v),
                            AtomicOp::Exchange => v,
                            AtomicOp::FAdd => (f32::from_bits(old) + f32::from_bits(v)).to_bits(),
                            AtomicOp::FMin => f32::from_bits(old).min(f32::from_bits(v)).to_bits(),
                            AtomicOp::FMax => f32::from_bits(old).max(f32::from_bits(v)).to_bits(),
                        };
                        self.store(*s, off, 1, [new, 0, 0, 0], l)?;
                        Some([old, 0, 0, 0])
                    }
                }
                Op::AtomicCompareExchange(s, off, exp, des) => {
                    if self.demoted[l] && !matches!(s, Space::Private(_)) {
                        Some([0; 4])
                    } else if fty.ty(*des) == Ty::I64 {
                        let off = s1(self, *off);
                        let exp = lane_u64(self.get(*exp, l));
                        let des = lane_u64(self.get(*des, l));
                        let old = lane_u64(self.load(*s, off, 2, l)?);
                        if old == exp {
                            self.store(*s, off, 2, u64_lane(des), l)?;
                        }
                        Some(u64_lane(old))
                    } else {
                        let off = self.get(*off, l)[0];
                        let exp = self.get(*exp, l)[0];
                        let des = self.get(*des, l)[0];
                        let old = self.load(*s, off, 1, l)?[0];
                        if old == exp {
                            self.store(*s, off, 1, [des, 0, 0, 0], l)?;
                        }
                        Some([old, 0, 0, 0])
                    }
                }
                Op::Barrier | Op::MemoryBarrier | Op::Deriv(..) => None,
                Op::ReadClock { device_scope } => {
                    let t = self.clock_tick;
                    self.clock_tick = self.clock_tick.wrapping_add(1);
                    Some(u64_lane(t.wrapping_add(u64::from(*device_scope))))
                }
                Op::Subgroup(..) => unreachable!("handled above"),
                Op::Yield(v) => {
                    let targets = *self.yields.last().unwrap();
                    for (t, s) in targets.iter().zip(v) {
                        let x = self.get(*s, l);
                        self.set(*t, l, x);
                    }
                    None
                }
                Op::Continue(v) => {
                    let vals: Vec<Lane> = v.iter().map(|s| self.get(*s, l)).collect();
                    self.cont.last_mut().unwrap()[l] = Some(vals);
                    self.status[l] = Status::Continued;
                    None
                }
                Op::Break(v) => {
                    let results = self.loops.last().unwrap().1;
                    for (t, s) in results.iter().zip(v) {
                        let x = self.get(*s, l);
                        self.set(*t, l, x);
                    }
                    self.status[l] = Status::Broke;
                    None
                }
                Op::Return => {
                    self.status[l] = Status::Returned;
                    None
                }
                Op::Discard => {
                    self.demoted[l] = true;
                    self.status[l] = Status::Returned;
                    None
                }
                Op::Demote => {
                    self.demoted[l] = true;
                    None
                }
                Op::Export(v) => {
                    if !self.demoted[l] {
                        let mut e = vec![];
                        for x in v {
                            let n = fty.ty(*x).comps();
                            e.extend_from_slice(&self.get(*x, l)[..n]);
                        }
                        self.exports[l] = e;
                    }
                    None
                }
                Op::ImageSample { image, sampler, coord, .. }
                | Op::ImageSampleBias { image, sampler, coord, .. }
                | Op::ImageSampleLod { image, sampler, coord, .. } => {
                    let img = self.images.get(image).ok_or_else(|| InterpError(format!("image {image:?} not bound")))?;
                    let samp = self.samplers.get(sampler).copied().unwrap_or_default();
                    let uv = self.get(*coord, l);
                    let rgba = img.sample(f(uv[0]), f(uv[1]), samp.linear, samp.clamp_edge);
                    Some(rgba.map(f32::to_bits))
                }
                Op::ImageGather { image, sampler, coord, component, .. } => {
                    let img = self.images.get(image).ok_or_else(|| InterpError(format!("image {image:?} not bound")))?;
                    let samp = self.samplers.get(sampler).copied().unwrap_or_default();
                    let uv = self.get(*coord, l);
                    let rgba = img.sample(f(uv[0]), f(uv[1]), samp.linear, samp.clamp_edge);
                    Some([rgba[*component as usize].to_bits(); 4])
                }
                Op::ImageSampleDref { image, sampler, coord, dref, .. } => {
                    let img = self.images.get(image).ok_or_else(|| InterpError(format!("image {image:?} not bound")))?;
                    let samp = self.samplers.get(sampler).copied().unwrap_or_default();
                    let uv = self.get(*coord, l);
                    let rgba = img.sample(f(uv[0]), f(uv[1]), samp.linear, samp.clamp_edge);
                    let ref_z = f(self.get(*dref, l)[0]);
                    let pass = if ref_z <= rgba[0] { 1.0f32 } else { 0.0f32 };
                    Some([pass.to_bits(), 0, 0, 0])
                }
                Op::ImageLoad { image, coord, dim, .. } => {
                    let img = self.images.get(image).ok_or_else(|| InterpError(format!("image {image:?} not bound")))?;
                    let c = self.get(*coord, l);
                    let rgba = if dim.is_subpass() {
                        if self.f.stage != Stage::Fragment {
                            return err("SubpassData ImageLoad outside Fragment stage".into());
                        }
                        let Some(g) = self.gfx.get(l) else {
                            return err("SubpassData ImageLoad outside a graphics stage".into());
                        };
                        let px = (g.frag_coord[0].floor() as i32).wrapping_add(c[0] as i32);
                        let py = (g.frag_coord[1].floor() as i32).wrapping_add(c[1] as i32);
                        img.fetch(px, py)
                    } else {
                        img.fetch(c[0] as i32, c[1] as i32)
                    };
                    Some(rgba.map(f32::to_bits))
                }
                Op::ImageStore { image, coord, texel, .. } => {
                    if !self.demoted[l] {
                        let c = self.get(*coord, l);
                        let t = self.get(*texel, l).map(f);
                        let img = self.images.get_mut(image).ok_or_else(|| InterpError(format!("image {image:?} not bound")))?;
                        img.store(c[0] as i32, c[1] as i32, t);
                    }
                    None
                }
                Op::ImageAtomic { op, image, coord, val, dim } => {
                    if self.demoted[l] {
                        Some([0; 4])
                    } else {
                        let c = self.get(*coord, l);
                        let (x, y) = (c[0] as i32, if matches!(dim, ImageDim::Dim1D | ImageDim::Dim1DArray) { 0 } else { c[1] as i32 });
                        let v = s1(self, *val);
                        let img = self.images.get_mut(image).ok_or_else(|| InterpError(format!("image {image:?} not bound")))?;
                        if x >= 0 && y >= 0 && (x as u32) < img.width && (y as u32) < img.height {
                            let mut tex = img.fetch(x, y);
                            let old = tex[0].to_bits();
                            let new = match op {
                                AtomicOp::Add => old.wrapping_add(v),
                                AtomicOp::And => old & v,
                                AtomicOp::Or => old | v,
                                AtomicOp::Xor => old ^ v,
                                AtomicOp::SMin => (old as i32).min(v as i32) as u32,
                                AtomicOp::SMax => (old as i32).max(v as i32) as u32,
                                AtomicOp::UMin => old.min(v),
                                AtomicOp::UMax => old.max(v),
                                AtomicOp::Exchange => v,
                                AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax => {
                                    return err("floating-point image atomics are not supported".to_string());
                                }
                            };
                            tex[0] = f32::from_bits(new);
                            img.store(x, y, tex);
                            Some([old, 0, 0, 0])
                        } else {
                            Some([0; 4])
                        }
                    }
                }
                Op::ImageAtomicCompareExchange { image, coord, expected, desired, dim } => {
                    if self.demoted[l] {
                        Some([0; 4])
                    } else {
                        let c = self.get(*coord, l);
                        let (x, y) = (c[0] as i32, if matches!(dim, ImageDim::Dim1D | ImageDim::Dim1DArray) { 0 } else { c[1] as i32 });
                        let exp = s1(self, *expected);
                        let des = s1(self, *desired);
                        let img = self.images.get_mut(image).ok_or_else(|| InterpError(format!("image {image:?} not bound")))?;
                        if x >= 0 && y >= 0 && (x as u32) < img.width && (y as u32) < img.height {
                            let mut tex = img.fetch(x, y);
                            let old = tex[0].to_bits();
                            if old == exp {
                                tex[0] = f32::from_bits(des);
                                img.store(x, y, tex);
                            }
                            Some([old, 0, 0, 0])
                        } else {
                            Some([0; 4])
                        }
                    }
                }
                Op::ImageQuerySize { image, .. } => {
                    let img = self.images.get(image).ok_or_else(|| InterpError(format!("image {image:?} not bound")))?;
                    Some([img.width, img.height, img.depth, 0])
                }
                Op::ImageQueryLevels { .. } | Op::ImageQueryLevelsIndexed { .. } => {
                    Some([1, 0, 0, 0])
                }
                Op::LoadIndexed { set, binding, array_index, offset, .. } => {
                    let ty = fty.ty(inst.result.unwrap());
                    let idx = s1(self, *array_index) as usize;
                    let off = s1(self, *offset) as usize;
                    if let Some(m) = self.buffer_arrays.get(&(*set, *binding)).and_then(|a| a.get(idx)) {
                        if ty == Ty::F16 {
                            let end = off.saturating_add(2);
                            if off % 2 != 0 || end > m.len() {
                                return err(format!("indexed load of 2 bytes at {off} out of range (size {})", m.len()));
                            }
                            let h = u16::from_le_bytes(m[off..end].try_into().unwrap());
                            Some([h as u32, 0, 0, 0])
                        } else {
                            let words = (ty.bytes() / 4) as usize;
                            let end = off.saturating_add(4 * words);
                            if off % 4 != 0 || end > m.len() {
                                return err(format!("indexed load of {} bytes at {off} out of range (size {})", 4 * words, m.len()));
                            }
                            let mut x = [0u32; 4];
                            for (i, c) in x.iter_mut().enumerate().take(words) {
                                let o = off + 4 * i;
                                *c = u32::from_le_bytes(m[o..o + 4].try_into().unwrap());
                            }
                            Some(x)
                        }
                    } else {
                        Some([0; 4])
                    }
                }
                Op::StoreIndexed { set, binding, array_index, offset, val, .. } => {
                    if !self.demoted[l] {
                        let idx = s1(self, *array_index) as usize;
                        let off = s1(self, *offset) as usize;
                        let ty = fty.ty(*val);
                        let x = self.get(*val, l);
                        if let Some(m) = self.buffer_arrays.get_mut(&(*set, *binding)).and_then(|a| a.get_mut(idx)) {
                            if ty == Ty::F16 {
                                let end = off.saturating_add(2);
                                if off % 2 != 0 || end > m.len() {
                                    return err(format!("indexed store of 2 bytes at {off} out of range (size {})", m.len()));
                                }
                                m[off..end].copy_from_slice(&(x[0] as u16).to_le_bytes());
                            } else {
                                let words = (ty.bytes() / 4) as usize;
                                let end = off.saturating_add(4 * words);
                                if off % 4 != 0 || end > m.len() {
                                    return err(format!("indexed store of {} bytes at {off} out of range (size {})", 4 * words, m.len()));
                                }
                                for (i, c) in x.iter().enumerate().take(words) {
                                    let o = off + 4 * i;
                                    m[o..o + 4].copy_from_slice(&c.to_le_bytes());
                                }
                            }
                        }
                    }
                    None
                }
                Op::AtomicIndexed { op, set, binding, array_index, offset, val, .. } => {
                    if self.demoted[l] {
                        Some([0; 4])
                    } else {
                        let idx = s1(self, *array_index) as usize;
                        let off = s1(self, *offset) as usize;
                        let val_lane = self.get(*val, l);
                        let is_64 = fty.ty(*val) == Ty::I64;
                        if let Some(m) = self.buffer_arrays.get_mut(&(*set, *binding)).and_then(|a| a.get_mut(idx)) {
                            if is_64 {
                                if off % 4 != 0 || off + 8 > m.len() {
                                    return err(format!("indexed 64-bit atomic at {off} out of range (size {})", m.len()));
                                }
                                let v = lane_u64(val_lane);
                                let old = u64::from_le_bytes(m[off..off + 8].try_into().unwrap());
                                let new = match op {
                                    AtomicOp::Add => old.wrapping_add(v),
                                    AtomicOp::And => old & v,
                                    AtomicOp::Or => old | v,
                                    AtomicOp::Xor => old ^ v,
                                    AtomicOp::SMin => (old as i64).min(v as i64) as u64,
                                    AtomicOp::SMax => (old as i64).max(v as i64) as u64,
                                    AtomicOp::UMin => old.min(v),
                                    AtomicOp::UMax => old.max(v),
                                    AtomicOp::Exchange => v,
                                    AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax => unreachable!("float atomics are 32-bit"),
                                };
                                m[off..off + 8].copy_from_slice(&new.to_le_bytes());
                                Some(u64_lane(old))
                            } else {
                                let v = val_lane[0];
                                if off % 4 != 0 || off + 4 > m.len() {
                                    return err(format!("indexed atomic at {off} out of range (size {})", m.len()));
                                }
                                let old = u32::from_le_bytes(m[off..off + 4].try_into().unwrap());
                                let new = match op {
                                    AtomicOp::Add => old.wrapping_add(v),
                                    AtomicOp::And => old & v,
                                    AtomicOp::Or => old | v,
                                    AtomicOp::Xor => old ^ v,
                                    AtomicOp::SMin => (old as i32).min(v as i32) as u32,
                                    AtomicOp::SMax => (old as i32).max(v as i32) as u32,
                                    AtomicOp::UMin => old.min(v),
                                    AtomicOp::UMax => old.max(v),
                                    AtomicOp::Exchange => v,
                                    AtomicOp::FAdd => (f32::from_bits(old) + f32::from_bits(v)).to_bits(),
                                    AtomicOp::FMin => f32::from_bits(old).min(f32::from_bits(v)).to_bits(),
                                    AtomicOp::FMax => f32::from_bits(old).max(f32::from_bits(v)).to_bits(),
                                };
                                m[off..off + 4].copy_from_slice(&new.to_le_bytes());
                                Some([old, 0, 0, 0])
                            }
                        } else {
                            Some([0; 4])
                        }
                    }
                }
                Op::AtomicCompareExchangeIndexed { set, binding, array_index, offset, expected, desired, .. } => {
                    if self.demoted[l] {
                        Some([0; 4])
                    } else {
                        let idx = s1(self, *array_index) as usize;
                        let off = s1(self, *offset) as usize;
                        let exp_lane = self.get(*expected, l);
                        let des_lane = self.get(*desired, l);
                        let is_64 = fty.ty(*desired) == Ty::I64;
                        if let Some(m) = self.buffer_arrays.get_mut(&(*set, *binding)).and_then(|a| a.get_mut(idx)) {
                            if is_64 {
                                if off % 4 != 0 || off + 8 > m.len() {
                                    return err(format!("indexed 64-bit cmpxchg at {off} out of range (size {})", m.len()));
                                }
                                let exp = lane_u64(exp_lane);
                                let des = lane_u64(des_lane);
                                let old = u64::from_le_bytes(m[off..off + 8].try_into().unwrap());
                                if old == exp {
                                    m[off..off + 8].copy_from_slice(&des.to_le_bytes());
                                }
                                Some(u64_lane(old))
                            } else {
                                let exp = exp_lane[0];
                                let des = des_lane[0];
                                if off % 4 != 0 || off + 4 > m.len() {
                                    return err(format!("indexed cmpxchg at {off} out of range (size {})", m.len()));
                                }
                                let old = u32::from_le_bytes(m[off..off + 4].try_into().unwrap());
                                if old == exp {
                                    m[off..off + 4].copy_from_slice(&des.to_le_bytes());
                                }
                                Some([old, 0, 0, 0])
                            }
                        } else {
                            Some([0; 4])
                        }
                    }
                }
                Op::ImageSampleIndexed { image, sampler, coord, dref, .. } => {
                    let (img_opt, samp_val): (Option<&ImageData>, SamplerData) = match (image, sampler) {
                        (DescriptorSource::Array { set, binding, index, .. }, None) => {
                            let idx = s1(self, *index) as usize;
                            match self.combined_image_arrays.get(&(*set, *binding)).and_then(|a| a.get(idx)) {
                                Some((im, sa)) => (Some(im), *sa),
                                None => (None, SamplerData::default()),
                            }
                        }
                        (img_src, Some(samp_src)) => {
                            let im = match img_src {
                                DescriptorSource::Scalar(s, b) => self.images.get(&(*s, *b)),
                                DescriptorSource::Array { set, binding, index, .. } => {
                                    let idx = s1(self, *index) as usize;
                                    self.image_arrays.get(&(*set, *binding)).and_then(|a| a.get(idx))
                                }
                            };
                            let sa = match samp_src {
                                DescriptorSource::Scalar(s, b) => self.samplers.get(&(*s, *b)).copied().unwrap_or_default(),
                                DescriptorSource::Array { set, binding, index, .. } => {
                                    let idx = s1(self, *index) as usize;
                                    self.sampler_arrays.get(&(*set, *binding)).and_then(|a| a.get(idx)).copied().unwrap_or_default()
                                }
                            };
                            (im, sa)
                        }
                        (DescriptorSource::Scalar(s, b), None) => (self.images.get(&(*s, *b)), SamplerData::default()),
                    };
                    if let Some(img) = img_opt {
                        let uv = self.get(*coord, l);
                        let rgba = img.sample(f(uv[0]), f(uv[1]), samp_val.linear, samp_val.clamp_edge);
                        if let Some(dr) = dref {
                            let ref_z = f(self.get(*dr, l)[0]);
                            let pass = if ref_z <= rgba[0] { 1.0f32 } else { 0.0f32 };
                            Some([pass.to_bits(), 0, 0, 0])
                        } else {
                            Some(rgba.map(f32::to_bits))
                        }
                    } else {
                        Some([0; 4])
                    }
                }
                Op::ImageLoadIndexed { set, binding, array_index, coord, .. } => {
                    let idx = s1(self, *array_index) as usize;
                    let c = self.get(*coord, l);
                    if let Some(img) = self
                        .image_arrays
                        .get(&(*set, *binding))
                        .and_then(|a| a.get(idx))
                        .or_else(|| self.combined_image_arrays.get(&(*set, *binding)).and_then(|a| a.get(idx)).map(|(im, _)| im))
                    {
                        let rgba = img.fetch(c[0] as i32, c[1] as i32);
                        Some(rgba.map(f32::to_bits))
                    } else {
                        Some([0; 4])
                    }
                }
                Op::ImageStoreIndexed { set, binding, array_index, coord, texel, .. } => {
                    if !self.demoted[l] {
                        let idx = s1(self, *array_index) as usize;
                        let c = self.get(*coord, l);
                        let t = self.get(*texel, l).map(f);
                        if let Some(img) = self.image_arrays.get_mut(&(*set, *binding)).and_then(|a| a.get_mut(idx)) {
                            img.store(c[0] as i32, c[1] as i32, t);
                        }
                    }
                    None
                }
                Op::ImageQuerySizeIndexed { set, binding, array_index, .. } => {
                    let idx = s1(self, *array_index) as usize;
                    if let Some(img) = self
                        .image_arrays
                        .get(&(*set, *binding))
                        .and_then(|a| a.get(idx))
                        .or_else(|| self.combined_image_arrays.get(&(*set, *binding)).and_then(|a| a.get(idx)).map(|(im, _)| im))
                    {
                        Some([img.width, img.height, img.depth, 0])
                    } else {
                        Some([0; 4])
                    }
                }
                Op::ImageAtomicIndexed { op, set, binding, array_index, coord, val, .. } => {
                    if self.demoted[l] {
                        Some([0; 4])
                    } else {
                        let idx = s1(self, *array_index) as usize;
                        let c = self.get(*coord, l);
                        let v = s1(self, *val);
                        let old = match self.image_arrays.get_mut(&(*set, *binding)).and_then(|a| a.get_mut(idx)) {
                            Some(img) if !img.texels.is_empty() => {
                                let w = (img.width as usize).max(1);
                                let h = (img.height as usize).max(1);
                                let x = (c[0] as usize).min(w - 1);
                                let y = (c[1] as usize).min(h - 1);
                                let i = (y * w + x).min(img.texels.len() - 1);
                                let old = img.texels[i][0].to_bits();
                                let new = match op {
                                    AtomicOp::Add => old.wrapping_add(v),
                                    AtomicOp::And => old & v,
                                    AtomicOp::Or => old | v,
                                    AtomicOp::Xor => old ^ v,
                                    AtomicOp::SMin => (old as i32).min(v as i32) as u32,
                                    AtomicOp::SMax => (old as i32).max(v as i32) as u32,
                                    AtomicOp::UMin => old.min(v),
                                    AtomicOp::UMax => old.max(v),
                                    AtomicOp::Exchange => v,
                                    AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax => {
                                        return err("floating-point image atomics are not supported".to_string());
                                    }
                                };
                                img.texels[i][0] = f32::from_bits(new);
                                old
                            }
                            _ => 0,
                        };
                        Some([old, 0, 0, 0])
                    }
                }
                Op::ImageAtomicCompareExchangeIndexed { set, binding, array_index, coord, expected, desired, .. } => {
                    if self.demoted[l] {
                        Some([0; 4])
                    } else {
                        let idx = s1(self, *array_index) as usize;
                        let c = self.get(*coord, l);
                        let e = s1(self, *expected);
                        let d = s1(self, *desired);
                        let old = match self.image_arrays.get_mut(&(*set, *binding)).and_then(|a| a.get_mut(idx)) {
                            Some(img) if !img.texels.is_empty() => {
                                let w = (img.width as usize).max(1);
                                let h = (img.height as usize).max(1);
                                let x = (c[0] as usize).min(w - 1);
                                let y = (c[1] as usize).min(h - 1);
                                let i = (y * w + x).min(img.texels.len() - 1);
                                let old = img.texels[i][0].to_bits();
                                if old == e {
                                    img.texels[i][0] = f32::from_bits(d);
                                }
                                old
                            }
                            _ => 0,
                        };
                        Some([old, 0, 0, 0])
                    }
                }
                Op::RayQueryInitialize { rq, rq_index, accel, ray_flags, cull_mask, origin, t_min, direction, t_max } => {
                    let key = (*rq, match rq_index {
                        Some(idx) => {
                            let cnt = fty.ray_query_arrays.iter().find(|(q, _)| q == rq).map(|(_, c)| *c).unwrap_or(1);
                            s1(self, *idx).min(cnt.saturating_sub(1))
                        }
                        None => 0,
                    });
                    let o = self.get(*origin, l);
                    let d = self.get(*direction, l);
                    let accel_binding = match *accel {
                        AccelTarget::Binding(s, b) => (s, b),
                        AccelTarget::DynamicVa(_) => {
                            return err("dynamic/BDA acceleration structure unsupported in GIR interpreter".into());
                        }
                    };
                    let st = RqState {
                        accel: accel_binding,
                        ray_flags: s1(self, *ray_flags),
                        cull_mask: s1(self, *cull_mask),
                        origin: [f(o[0]), f(o[1]), f(o[2])],
                        t_min: f(s1(self, *t_min)),
                        dir: [f(d[0]), f(d[1]), f(d[2])],
                        t_max: f(s1(self, *t_max)),
                        next_tri: 0,
                        proceeded: false,
                        committed: RqHit::default(),
                        candidate: RqHit::default(),
                    };
                    self.ray_queries[l].insert(key, st);
                    None
                }
                Op::RayQueryProceed { rq, rq_index } => {
                    let key = (*rq, match rq_index {
                        Some(idx) => {
                            let cnt = fty.ray_query_arrays.iter().find(|(q, _)| q == rq).map(|(_, c)| *c).unwrap_or(1);
                            s1(self, *idx).min(cnt.saturating_sub(1))
                        }
                        None => 0,
                    });
                    let st = self.ray_queries[l].get_mut(&key).ok_or_else(|| InterpError("uninitialized ray query".into()))?;
                    let accel = self.accels.get(&st.accel).ok_or_else(|| InterpError(format!("accel {:?} not bound", st.accel)))?;
                    let mut hit_found = false;
                    while st.next_tri < accel.tris.len() {
                        let tri = &accel.tris[st.next_tri];
                        st.next_tri += 1;
                        if (tri.mask as u32 & st.cull_mask) == 0 {
                            continue;
                        }
                        if let Some((t, u, v, front)) = ray_tri_intersect(st.origin, st.dir, st.t_min, st.t_max, tri) {
                            let h = RqHit {
                                hit_type: 1,
                                t,
                                bary: [u, v],
                                geom_idx: tri.geom_idx,
                                prim_idx: tri.prim_idx,
                                inst_custom_idx: tri.inst_custom_idx,
                                inst_id: tri.inst_id,
                                sbt_off: tri.sbt_off,
                                front_face: front,
                                opaque: tri.opaque,
                            };
                            let terminate_on_first = (st.ray_flags & 4) != 0;
                            if tri.opaque {
                                st.t_max = t;
                                st.committed = h;
                                if terminate_on_first {
                                    st.next_tri = accel.tris.len();
                                    break;
                                }
                            } else {
                                st.candidate = h;
                                hit_found = true;
                                break;
                            }
                        }
                    }
                    st.proceeded = true;
                    Some([hit_found as u32, 0, 0, 0])
                }
                Op::RayQueryTerminate { rq, rq_index } => {
                    let key = (*rq, match rq_index {
                        Some(idx) => {
                            let cnt = fty.ray_query_arrays.iter().find(|(q, _)| q == rq).map(|(_, c)| *c).unwrap_or(1);
                            s1(self, *idx).min(cnt.saturating_sub(1))
                        }
                        None => 0,
                    });
                    if let Some(st) = self.ray_queries[l].get_mut(&key) {
                        if let Some(accel) = self.accels.get(&st.accel) {
                            st.next_tri = accel.tris.len();
                        }
                    }
                    None
                }
                Op::RayQueryGenerateIntersection { rq, rq_index, hit_t } => {
                    let key = (*rq, match rq_index {
                        Some(idx) => {
                            let cnt = fty.ray_query_arrays.iter().find(|(q, _)| q == rq).map(|(_, c)| *c).unwrap_or(1);
                            s1(self, *idx).min(cnt.saturating_sub(1))
                        }
                        None => 0,
                    });
                    let t = f(s1(self, *hit_t));
                    if let Some(st) = self.ray_queries[l].get_mut(&key) {
                        if t >= st.t_min && t <= st.t_max {
                            st.candidate.t = t;
                            st.t_max = t;
                            st.committed = st.candidate.clone();
                            st.committed.hit_type = 2;
                        }
                    }
                    None
                }
                Op::RayQueryConfirmIntersection { rq, rq_index } => {
                    let key = (*rq, match rq_index {
                        Some(idx) => {
                            let cnt = fty.ray_query_arrays.iter().find(|(q, _)| q == rq).map(|(_, c)| *c).unwrap_or(1);
                            s1(self, *idx).min(cnt.saturating_sub(1))
                        }
                        None => 0,
                    });
                    if let Some(st) = self.ray_queries[l].get_mut(&key) {
                        if st.candidate.hit_type != 0 {
                            st.t_max = st.candidate.t;
                            st.committed = st.candidate.clone();
                        }
                    }
                    None
                }
                Op::RayQueryGet { rq, rq_index, field, committed } => {
                    let key = (*rq, match rq_index {
                        Some(idx) => {
                            let cnt = fty.ray_query_arrays.iter().find(|(q, _)| q == rq).map(|(_, c)| *c).unwrap_or(1);
                            s1(self, *idx).min(cnt.saturating_sub(1))
                        }
                        None => 0,
                    });
                    let st = self.ray_queries[l].get(&key).ok_or_else(|| InterpError("uninitialized ray query".into()))?;
                    let use_committed = committed.map_or(true, |c| s1(self, c) != 0);
                    let hit = if use_committed { &st.committed } else { &st.candidate };
                    Some(match field {
                        RayQueryField::IntersectionType => [hit.hit_type, 0, 0, 0],
                        RayQueryField::T => [b(if hit.hit_type != 0 { hit.t } else { st.t_max }), 0, 0, 0],
                        RayQueryField::InstanceCustomIndex => [hit.inst_custom_idx, 0, 0, 0],
                        RayQueryField::InstanceId => [hit.inst_id, 0, 0, 0],
                        RayQueryField::InstanceSbtOffset => [hit.sbt_off, 0, 0, 0],
                        RayQueryField::GeometryIndex => [hit.geom_idx, 0, 0, 0],
                        RayQueryField::PrimitiveIndex => [hit.prim_idx, 0, 0, 0],
                        RayQueryField::Barycentrics => [b(hit.bary[0]), b(hit.bary[1]), 0, 0],
                        RayQueryField::FrontFace => [hit.front_face as u32, 0, 0, 0],
                        RayQueryField::CandidateAabbOpaque => [hit.opaque as u32, 0, 0, 0],
                        RayQueryField::WorldRayOrigin | RayQueryField::ObjectRayOrigin => [b(st.origin[0]), b(st.origin[1]), b(st.origin[2]), 0],
                        RayQueryField::WorldRayDirection | RayQueryField::ObjectRayDirection => [b(st.dir[0]), b(st.dir[1]), b(st.dir[2]), 0],
                        RayQueryField::RayTMin => [b(st.t_min), 0, 0, 0],
                        RayQueryField::RayFlags => [st.ray_flags, 0, 0, 0],
                        RayQueryField::ObjectToWorldCol(c) | RayQueryField::WorldToObjectCol(c) => {
                            let one = 1.0f32.to_bits();
                            match c {
                                0 => [one, 0, 0, 0],
                                1 => [0, one, 0, 0],
                                2 => [0, 0, one, 0],
                                _ => [0, 0, 0, 0],
                            }
                        }
                    })
                }
                Op::TraceRay { .. } | Op::ReportIntersection { .. } | Op::IgnoreIntersection | Op::TerminateRay | Op::ExecuteCallable { .. } => {
                    return err("ray tracing pipeline dispatch requires multi-stage runner".into());
                }
                Op::ArrayLength { set, binding, member_offset, array_stride } => {
                    if *array_stride == 0 {
                        return err("ArrayLength with zero stride".into());
                    }
                    let buf = self.buffers.get(&(*set, *binding)).ok_or_else(|| {
                        InterpError(format!("buffer ({set}, {binding}) not bound"))
                    })?;
                    let len = buf.len().saturating_sub(*member_offset as usize) / (*array_stride as usize);
                    let len_u32 = u32::try_from(len).unwrap_or(u32::MAX);
                    Some([len_u32, 0, 0, 0])
                }
                Op::LoadAccelStructVa { .. } => {
                    return err("LoadAccelStructVa unsupported in GIR interpreter".into());
                }
            };
            if let (Some(r), Some(x)) = (inst.result, x) {
                self.set(r, l, x);
            }
        }
        Ok(())
    }

    fn region(&mut self, r: &'a Region, mask: &[bool]) -> Result<(), InterpError> {
        for node in r {
            let eff = self.eff(mask);
            if !eff.iter().any(|x| *x) {
                return Ok(());
            }
            match node {
                Node::Inst(i) => self.inst(i, &eff)?,
                Node::If { cond, then, els, results } => {
                    let t: Vec<bool> = (0..self.n).map(|l| eff[l] && self.s(*cond, l) != 0).collect();
                    let e: Vec<bool> = (0..self.n).map(|l| eff[l] && self.s(*cond, l) == 0).collect();
                    self.yields.push(results);
                    self.region(then, &t)?;
                    self.region(els, &e)?;
                    self.yields.pop();
                }
                Node::Loop { inits, params, body, results } => {
                    for l in 0..self.n {
                        if eff[l] {
                            for (p, i) in params.iter().zip(inits) {
                                let x = self.get(*i, l);
                                self.set(*p, l, x);
                            }
                        }
                    }
                    let mut members = eff.clone();
                    self.loops.push((params, results));
                    self.cont.push(vec![None; self.n]);
                    let mut iters = 0u64;
                    while members.iter().any(|x| *x) {
                        iters += 1;
                        if iters > 1 << 24 {
                            return err("loop did not terminate after 2^24 iterations".into());
                        }
                        self.region(body, &members)?;
                        for l in 0..self.n {
                            if !members[l] {
                                continue;
                            }
                            match self.status[l] {
                                Status::Continued | Status::Running => {
                                    self.status[l] = Status::Running;
                                    if let Some(v) = self.cont.last_mut().unwrap()[l].take() {
                                        for (p, x) in params.iter().zip(v) {
                                            self.set(*p, l, x);
                                        }
                                    }
                                }
                                Status::Broke => {
                                    self.status[l] = Status::Running;
                                    members[l] = false;
                                }
                                Status::Returned => members[l] = false,
                            }
                        }
                    }
                    self.cont.pop();
                    self.loops.pop();
                }
            }
        }
        Ok(())
    }
}

/// Run `f` over `groups` workgroups against `buffers`.
pub fn run(f: &Function, groups: [u32; 3], buffers: &mut Buffers) -> Result<(), InterpError> {
    let mut res = Resources {
        buffers: std::mem::take(buffers),
        ..Default::default()
    };
    let out = run_with_resources(f, groups, &mut res);
    *buffers = res.buffers;
    out
}

/// Run `f` over `groups` workgroups against [`Resources`] (buffers, images, samplers, accel structs).
pub fn run_with_resources(f: &Function, groups: [u32; 3], res: &mut Resources) -> Result<(), InterpError> {
    let n = (f.local_size[0] * f.local_size[1] * f.local_size[2]) as usize;
    for (set, binding) in &f.buffers {
        if !res.buffers.contains_key(&(*set, *binding)) {
            return err(format!("buffer ({set}, {binding}) not bound"));
        }
    }
    for z in 0..groups[2] {
        for y in 0..groups[1] {
            for x in 0..groups[0] {
                let mut wg = Wg {
                    f,
                    n,
                    wg_id: [x, y, z],
                    groups,
                    vals: vec![vec![[0; 4]; n]; f.types.len()],
                    status: vec![Status::Running; n],
                    demoted: vec![false; n],
                    private: vec![f.privates.iter().map(|b| vec![0u8; *b as usize]).collect(); n],
                    shared: vec![0u8; f.workgroup_bytes as usize],
                    buffers: &mut res.buffers,
                    images: &mut res.images,
                    samplers: &res.samplers,
                    accels: &res.accels,
                    buffer_arrays: &mut res.buffer_arrays,
                    image_arrays: &mut res.image_arrays,
                    sampler_arrays: &res.sampler_arrays,
                    combined_image_arrays: &res.combined_image_arrays,
                    ray_queries: vec![HashMap::new(); n],
                    cont: vec![],
                    yields: vec![],
                    loops: vec![],
                    gfx: &[],
                    input_mem: vec![],
                    exports: vec![],
                    clock_tick: 1,
                };
                let mask = vec![true; n];
                wg.region(&f.body, &mask)?;
            }
        }
    }
    Ok(())
}

/// Run a vertex or fragment shader: one invocation per entry of `invs`,
/// all in one group (so subgroups are runs of [`SUBGROUP_SIZE`]
/// invocations in order). Returns each invocation's exported outputs, the
/// components of [`Function::outputs`] flattened in order (empty if it
/// exported nothing).
pub fn run_graphics(f: &Function, invs: &[Invocation], buffers: &mut Buffers) -> Result<Vec<Vec<u32>>, InterpError> {
    let mut res = Resources {
        buffers: std::mem::take(buffers),
        ..Default::default()
    };
    let out = run_graphics_with_resources(f, invs, &mut res);
    *buffers = res.buffers;
    out
}

/// Run a vertex or fragment shader against [`Resources`].
pub fn run_graphics_with_resources(
    f: &Function,
    invs: &[Invocation],
    res: &mut Resources,
) -> Result<Vec<Vec<u32>>, InterpError> {
    let n = invs.len();
    for (set, binding) in &f.buffers {
        if !res.buffers.contains_key(&(*set, *binding)) {
            return err(format!("buffer ({set}, {binding}) not bound"));
        }
    }
    let mut input_mem = vec![];
    for (l, inv) in invs.iter().enumerate() {
        let mut m = vec![];
        for (i, inp) in f.inputs.iter().enumerate() {
            let Some(v) = inv.inputs.get(i) else { return err(format!("invocation {l}: input {i} not supplied")) };
            if v.len() != inp.ty.comps() {
                return err(format!("invocation {l}: input {i} has {} components, wants {}", v.len(), inp.ty.comps()));
            }
            m.push(v.iter().flat_map(|x| x.to_le_bytes()).collect());
        }
        input_mem.push(m);
    }
    let mut wg = Wg {
        f,
        n,
        wg_id: [0; 3],
        groups: [1, 1, 1],
        vals: vec![vec![[0; 4]; n]; f.types.len()],
        status: vec![Status::Running; n],
        demoted: vec![false; n],
        private: vec![f.privates.iter().map(|b| vec![0u8; *b as usize]).collect(); n],
        shared: vec![],
        buffers: &mut res.buffers,
        images: &mut res.images,
        samplers: &res.samplers,
        accels: &res.accels,
        buffer_arrays: &mut res.buffer_arrays,
        image_arrays: &mut res.image_arrays,
        sampler_arrays: &res.sampler_arrays,
        combined_image_arrays: &res.combined_image_arrays,
        ray_queries: vec![HashMap::new(); n],
        cont: vec![],
        yields: vec![],
        loops: vec![],
        gfx: invs,
        input_mem,
        exports: vec![vec![]; n],
        clock_tick: 1,
    };
    let mask = vec![true; n];
    wg.region(&f.body, &mask)?;
    Ok(wg.exports)
}
