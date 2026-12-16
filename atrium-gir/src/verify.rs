//! Structural and type checks for GIR. Run after building and after every
//! pass in tests.

use crate::*;
use std::collections::HashSet;

/// A verifier failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyError(pub String);

#[derive(Clone, Copy)]
enum Ctx<'a> {
    /// Inside an `if` arm with these results.
    Arm(&'a [ValueId]),
    /// Directly in a loop body or the function body.
    Plain,
}

struct V<'a> {
    f: &'a Function,
    defined: HashSet<ValueId>,
    /// Visible values, as a stack of scopes.
    scopes: Vec<Vec<ValueId>>,
    /// Innermost loop's (params, results), if any.
    loops: Vec<(&'a [ValueId], &'a [ValueId])>,
}

fn err<T>(s: String) -> Result<T, VerifyError> {
    Err(VerifyError(s))
}

impl<'a> V<'a> {
    fn visible(&self, v: ValueId) -> bool {
        self.scopes.iter().any(|s| s.contains(&v))
    }

    fn define(&mut self, v: ValueId) -> Result<(), VerifyError> {
        if v.0 as usize >= self.f.types.len() {
            return err(format!("{v} has no type"));
        }
        if !self.defined.insert(v) {
            return err(format!("{v} defined twice"));
        }
        self.scopes.last_mut().unwrap().push(v);
        Ok(())
    }

    fn use_(&self, v: ValueId) -> Result<(), VerifyError> {
        if !self.visible(v) {
            return err(format!("{v} used where it is not defined"));
        }
        Ok(())
    }

    fn same_types(&self, what: &str, a: &[ValueId], b: &[ValueId]) -> Result<(), VerifyError> {
        if a.len() != b.len() {
            return err(format!("{what}: {} values for {} slots", a.len(), b.len()));
        }
        for (x, y) in a.iter().zip(b) {
            let tx = self.f.checked_ty(*x).ok_or_else(|| VerifyError(format!("{what}: {x} has no type")))?;
            let ty = self.f.checked_ty(*y).ok_or_else(|| VerifyError(format!("{what}: {y} has no type")))?;
            if tx != ty {
                return err(format!("{what}: {x} is {tx} but slot {y} is {ty}"));
            }
        }
        Ok(())
    }

    fn region(&mut self, r: &'a Region, ctx: Ctx<'a>) -> Result<(), VerifyError> {
        self.scopes.push(vec![]);
        for (i, n) in r.iter().enumerate() {
            let last = i + 1 == r.len();
            match n {
                Node::Inst(inst) => {
                    for o in inst.op.operands() {
                        self.use_(o)?;
                    }
                    if inst.op.is_terminator() && !last {
                        return err(format!("{:?} is not last in its region", inst.op));
                    }
                    match &inst.op {
                        Op::Yield(v) => match ctx {
                            Ctx::Arm(res) => self.same_types("yield", v, res)?,
                            Ctx::Plain => return err("yield outside an if arm".into()),
                        },
                        Op::Continue(v) => match self.loops.last() {
                            Some((params, _)) => self.same_types("continue", v, params)?,
                            None => return err("continue outside a loop".into()),
                        },
                        Op::Break(v) => match self.loops.last() {
                            Some((_, res)) => self.same_types("break", v, res)?,
                            None => return err("break outside a loop".into()),
                        },
                        _ => {}
                    }
                    if let Some(v) = inst.result {
                        if self.f.checked_ty(v).is_none() {
                            return err(format!("{v} has no type"));
                        }
                    }
                    self.check_types(inst)?;
                    if let Some(v) = inst.result {
                        self.define(v)?;
                    }
                }
                Node::If { cond, then, els, results } => {
                    self.use_(*cond)?;
                    if self.f.ty(*cond) != Ty::BOOL {
                        return err(format!("if condition {cond} is not bool"));
                    }
                    for arm in [then, els] {
                        if !results.is_empty() && !ends_with_terminator(arm) {
                            return err("if arm with results must end in a terminator".into());
                        }
                        self.region(arm, Ctx::Arm(results))?;
                    }
                    for v in results {
                        self.define(*v)?;
                    }
                }
                Node::Loop { inits, params, body, results } => {
                    for v in inits {
                        self.use_(*v)?;
                    }
                    self.same_types("loop inits", inits, params)?;
                    if !params.is_empty() && !ends_with_terminator(body) && !never_falls(body) {
                        return err("loop body with parameters must end in a terminator".into());
                    }
                    self.scopes.push(vec![]);
                    for v in params {
                        self.define(*v)?;
                    }
                    self.loops.push((params, results));
                    self.region(body, Ctx::Plain)?;
                    self.loops.pop();
                    self.scopes.pop();
                    for v in results {
                        self.define(*v)?;
                    }
                }
            }
        }
        self.scopes.pop();
        Ok(())
    }

    fn check_types(&self, inst: &Inst) -> Result<(), VerifyError> {
        let ty = |v: ValueId| self.f.ty(v);
        let res = inst.result.map(|v| ty(v));
        let bad = || err(format!("type error in {:?} -> {:?}", inst.op, res));
        let space_ok = |sp: &Space| match sp {
            Space::Private(i) => (*i as usize) < self.f.privates.len(),
            _ => true,
        };
        let image_coord_ok = |coord_ty: Ty, dim: ImageDim| -> bool {
            let min_comps = match dim {
                ImageDim::Dim1D => 1,
                ImageDim::Dim1DArray | ImageDim::Dim2D => 2,
                ImageDim::Dim3D | ImageDim::Dim2DArray | ImageDim::Cube => 3,
                ImageDim::CubeArray => 4,
                ImageDim::SubpassData | ImageDim::SubpassDataMs => return false,
            };
            coord_ty.scalar() == Scalar::F32 && coord_ty.comps() >= min_comps
        };
        let needs_result = !matches!(
            inst.op,
            Op::Store(..)
                | Op::StoreIndexed { .. }
                | Op::Barrier
                | Op::MemoryBarrier
                | Op::Yield(_)
                | Op::Continue(_)
                | Op::Break(_)
                | Op::Return
                | Op::Discard
                | Op::Demote
                | Op::Export(_)
                | Op::ImageStore { .. }
                | Op::ImageStoreIndexed { .. }
                | Op::RayQueryInitialize { .. }
                | Op::RayQueryTerminate { .. }
                | Op::RayQueryGenerateIntersection { .. }
                | Op::RayQueryConfirmIntersection { .. }
                | Op::TraceRay { .. }
                | Op::IgnoreIntersection
                | Op::TerminateRay
                | Op::ExecuteCallable { .. }
        );
        let has_desc_array = |set: u32, binding: u32, kind: DescriptorArrayKind| {
            self.f
                .descriptor_arrays
                .iter()
                .any(|d| d.set == set && d.binding == binding && d.kind == kind)
        };
        if needs_result != res.is_some() {
            return bad();
        }
        let ok = match &inst.op {
            Op::Builtin(Builtin::HelperInvocation) => self.f.stage == Stage::Fragment && res == Some(Ty::BOOL),
            Op::Builtin(Builtin::DrawIndex) => self.f.stage == Stage::Vertex && res == Some(Ty::I32),
            Op::Builtin(Builtin::ViewIndex) => matches!(self.f.stage, Stage::Vertex | Stage::Fragment) && res == Some(Ty::I32),
            Op::Builtin(Builtin::ObjectToWorldCol(c)) | Op::Builtin(Builtin::WorldToObjectCol(c)) => {
                *c < 4 && res == Some(Ty::V(Scalar::F32, 3))
            }
            Op::Const(_) => matches!(res, Some(Ty::S(s)) if s != Scalar::I64),
            Op::ConstI64(_) => res == Some(Ty::I64),
            Op::Builtin(_) => matches!(res, Some(Ty::S(_))) || matches!(inst.op, Op::Builtin(_)),
            Op::Un(o, a) => {
                let t = ty(*a);
                let is_int = matches!(t, Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64);
                Some(t) == res
                    && match o {
                        UnOp::Not => is_int || t == Ty::BOOL,
                        UnOp::INeg => is_int,
                        UnOp::Clz | UnOp::BitReverse => t == Ty::I32,
                        _ => t == Ty::F32,
                    }
            }
            Op::Bin(o, a, b) => {
                let t = ty(*a);
                let tb = ty(*b);
                let is_int = |x: Ty| matches!(x, Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64);
                let shift_ok = matches!(o, BinOp::Shl | BinOp::LShr | BinOp::AShr)
                    && is_int(t)
                    && is_int(tb);
                (t == tb || shift_ok)
                    && Some(t) == res
                    && match o {
                        BinOp::And | BinOp::Or | BinOp::Xor => is_int(t) || t == Ty::BOOL,
                        BinOp::FAdd | BinOp::FSub | BinOp::FMul | BinOp::FDiv | BinOp::FMin | BinOp::FMax => t == Ty::F32,
                        BinOp::IAdd | BinOp::ISub | BinOp::IMul | BinOp::UDiv | BinOp::SDiv | BinOp::UMod | BinOp::SRem
                        | BinOp::Shl | BinOp::LShr | BinOp::AShr => is_int(t),
                    }
            }
            Op::IntDot { a, b, acc, packed, .. } => {
                let ta = ty(*a);
                let tb = ty(*b);
                let elem_bytes = if *packed {
                    if ta != Ty::I32 || tb != Ty::I32 { 0 } else { 1 }
                } else if ta == tb {
                    match ta {
                        Ty::V(s, n) if (2..=4).contains(&n)
                            && matches!(s, Scalar::I8 | Scalar::I16 | Scalar::I32) => s.bytes(),
                        _ => 0,
                    }
                } else {
                    0
                };
                elem_bytes > 0
                    && matches!(res, Some(r) if matches!(r, Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64) && r.bytes() >= elem_bytes)
                    && acc.map_or(true, |c| Some(ty(c)) == res)
            }
            Op::Fma(a, b, c) => [*a, *b, *c].iter().all(|v| ty(*v) == Ty::F32) && res == Some(Ty::F32),
            Op::Cmp(o, a, b) => {
                let t = ty(*a);
                let is_int = matches!(t, Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64);
                t == ty(*b)
                    && res == Some(Ty::BOOL)
                    && match o {
                        CmpOp::IEq | CmpOp::INe => is_int || t == Ty::BOOL,
                        CmpOp::ULt | CmpOp::ULe | CmpOp::SLt | CmpOp::SLe => is_int,
                        _ => t == Ty::F32,
                    }
            }
            Op::Select(c, a, b) => ty(*c) == Ty::BOOL && ty(*a) == ty(*b) && res == Some(ty(*a)),
            Op::Conv(o, a) => {
                let int_bytes = |t: Ty| match t {
                    Ty::I8 => Some(1u32),
                    Ty::I16 => Some(2),
                    Ty::I32 => Some(4),
                    Ty::I64 => Some(8),
                    _ => None,
                };
                match o {
                    ConvOp::SToF | ConvOp::UToF => ty(*a) == Ty::I32 && res == Some(Ty::F32),
                    ConvOp::FToS | ConvOp::FToU => ty(*a) == Ty::F32 && res == Some(Ty::I32),
                    ConvOp::BoolToI => ty(*a) == Ty::BOOL && res == Some(Ty::I32),
                    ConvOp::I32ToI64S | ConvOp::I32ToI64U => ty(*a) == Ty::I32 && res == Some(Ty::I64),
                    ConvOp::I64ToI32 => ty(*a) == Ty::I64 && res == Some(Ty::I32),
                    ConvOp::F16ToF32 => ty(*a) == Ty::F16 && res == Some(Ty::F32),
                    ConvOp::F32ToF16 => ty(*a) == Ty::F32 && res == Some(Ty::F16),
                    ConvOp::SExt | ConvOp::ZExt => match (int_bytes(ty(*a)), res.and_then(int_bytes)) {
                        (Some(sb), Some(db)) => sb < db,
                        _ => false,
                    },
                    ConvOp::Trunc => match (int_bytes(ty(*a)), res.and_then(int_bytes)) {
                        (Some(sb), Some(db)) => sb > db,
                        _ => false,
                    },
                }
            }
            Op::Bitcast(a) => {
                let src = ty(*a);
                src.scalar() != Scalar::Bool
                    && res.is_some_and(|r| r.scalar() != Scalar::Bool && r.bytes() == src.bytes())
            }
            Op::Construct(v) => match res {
                Some(Ty::V(s, n)) => v.len() == n as usize && v.iter().all(|x| ty(*x) == Ty::S(s)),
                _ => false,
            },
            Op::Extract(a, i) => match ty(*a) {
                Ty::V(s, n) => *i < n && res == Some(Ty::S(s)),
                _ => false,
            },
            Op::Load(sp, o) => {
                let off_ty = if *sp == Space::PhysicalGlobal { Ty::I64 } else { Ty::I32 };
                space_ok(sp) && ty(*o) == off_ty
            }
            Op::Store(sp, o, _) => {
                let off_ty = if *sp == Space::PhysicalGlobal { Ty::I64 } else { Ty::I32 };
                space_ok(sp) && ty(*o) == off_ty
            }
            Op::Atomic(op, sp, o, v) => {
                let off_ty = if *sp == Space::PhysicalGlobal { Ty::I64 } else { Ty::I32 };
                let vt = ty(*v);
                let ty_ok = match op {
                    AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax => vt == Ty::F32,
                    AtomicOp::Exchange => matches!(vt, Ty::I32 | Ty::I64 | Ty::F32),
                    _ => matches!(vt, Ty::I32 | Ty::I64),
                };
                space_ok(sp) && ty(*o) == off_ty && ty_ok && res == Some(vt)
            }
            Op::AtomicCompareExchange(sp, o, e, d) => {
                let off_ty = if *sp == Space::PhysicalGlobal { Ty::I64 } else { Ty::I32 };
                let et = ty(*e);
                space_ok(sp) && ty(*o) == off_ty && (et == Ty::I32 || et == Ty::I64) && ty(*d) == et && res == Some(et)
            }
            Op::Barrier
            | Op::MemoryBarrier => true,
            Op::ReadClock { .. } => res == Some(Ty::I64),
            Op::Yield(_)
            | Op::Continue(_)
            | Op::Break(_)
            | Op::Return
            | Op::Discard
            | Op::Demote
            | Op::IgnoreIntersection
            | Op::TerminateRay => true,
            Op::Deriv(_, a) => ty(*a) == Ty::F32 && res == Some(Ty::F32),
            Op::ImageSample { coord, dim, .. } => image_coord_ok(ty(*coord), *dim) && matches!(res, Some(Ty::V(Scalar::F32 | Scalar::I32, 4))),
            Op::ImageSampleBias { coord, bias, dim, .. } => image_coord_ok(ty(*coord), *dim) && ty(*bias) == Ty::F32 && matches!(res, Some(Ty::V(Scalar::F32 | Scalar::I32, 4))),
            Op::ImageSampleLod { coord, lod, dim, .. } => image_coord_ok(ty(*coord), *dim) && ty(*lod) == Ty::F32 && matches!(res, Some(Ty::V(Scalar::F32 | Scalar::I32, 4))),
            Op::ImageGather { coord, component, dim, .. } => {
                image_coord_ok(ty(*coord), *dim)
                    && *component < 4
                    && matches!(res, Some(Ty::V(Scalar::F32 | Scalar::I32, 4)))
            }
            Op::ImageSampleDref { coord, dref, lod, dim, .. } => {
                image_coord_ok(ty(*coord), *dim) && ty(*dref) == Ty::F32 && lod.map_or(true, |l| ty(l) == Ty::F32) && res == Some(Ty::F32)
            }
            Op::ImageLoad { coord, lod, sample, dim, .. } => {
                let subpass_ok = match dim {
                    ImageDim::SubpassData => {
                        self.f.stage == Stage::Fragment
                            && lod.is_none()
                            && sample.is_none()
                            && ty(*coord) == Ty::V(Scalar::I32, 2)
                    }
                    ImageDim::SubpassDataMs => {
                        self.f.stage == Stage::Fragment
                            && lod.is_none()
                            && sample.is_some()
                            && ty(*coord) == Ty::V(Scalar::I32, 2)
                    }
                    _ => true,
                };
                subpass_ok
                    && ty(*coord).scalar() == Scalar::I32
                    && lod.map_or(true, |l| ty(l) == Ty::I32)
                    && sample.map_or(true, |s| ty(s) == Ty::I32 && lod.is_none() && (2..=3).contains(&ty(*coord).comps()))
                    && matches!(res, Some(Ty::V(_, 4)))
            }
            Op::ImageStore { coord, texel, .. } => ty(*coord).scalar() == Scalar::I32 && matches!(ty(*texel), Ty::V(_, 4)),
            Op::ImageAtomic { op, coord, val, dim, .. } => {
                !matches!(op, AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax)
                    && !dim.is_subpass()
                    && ty(*coord).scalar() == Scalar::I32
                    && ty(*val) == Ty::I32
                    && res == Some(Ty::I32)
            }
            Op::ImageAtomicCompareExchange { coord, expected, desired, dim, .. } => {
                !dim.is_subpass()
                    && ty(*coord).scalar() == Scalar::I32
                    && ty(*expected) == Ty::I32
                    && ty(*desired) == Ty::I32
                    && res == Some(Ty::I32)
            }
            Op::ImageQuerySize { lod, .. } => lod.map_or(true, |l| ty(l) == Ty::I32) && matches!(res, Some(Ty::V(Scalar::I32, _)) | Some(Ty::I32)),
            Op::ImageQueryLevels { .. } => res == Some(Ty::I32),
            Op::RayQueryInitialize { rq, rq_index, accel, ray_flags, cull_mask, origin, t_min, direction, t_max } => {
                let idx_ok = match rq_index {
                    Some(idx) => ty(*idx) == Ty::I32 && self.f.ray_query_arrays.iter().any(|(q, _)| q == rq),
                    None => true,
                };
                let accel_ok = match accel {
                    AccelTarget::Binding(_, _) => true,
                    AccelTarget::DynamicVa(va) => ty(*va) == Ty::V(Scalar::I32, 2),
                };
                idx_ok
                    && accel_ok
                    && ty(*ray_flags) == Ty::I32
                    && ty(*cull_mask) == Ty::I32
                    && ty(*origin) == Ty::V(Scalar::F32, 3)
                    && ty(*t_min) == Ty::F32
                    && ty(*direction) == Ty::V(Scalar::F32, 3)
                    && ty(*t_max) == Ty::F32
            }
            Op::RayQueryProceed { rq, rq_index } => {
                let idx_ok = match rq_index {
                    Some(idx) => ty(*idx) == Ty::I32 && self.f.ray_query_arrays.iter().any(|(q, _)| q == rq),
                    None => true,
                };
                idx_ok && res == Some(Ty::BOOL)
            }
            Op::RayQueryTerminate { rq, rq_index } | Op::RayQueryConfirmIntersection { rq, rq_index } => {
                match rq_index {
                    Some(idx) => ty(*idx) == Ty::I32 && self.f.ray_query_arrays.iter().any(|(q, _)| q == rq),
                    None => true,
                }
            }
            Op::RayQueryGenerateIntersection { rq, rq_index, hit_t } => {
                let idx_ok = match rq_index {
                    Some(idx) => ty(*idx) == Ty::I32 && self.f.ray_query_arrays.iter().any(|(q, _)| q == rq),
                    None => true,
                };
                idx_ok && ty(*hit_t) == Ty::F32
            }
            Op::RayQueryGet { rq, rq_index, field, committed } => {
                let idx_ok = match rq_index {
                    Some(idx) => ty(*idx) == Ty::I32 && self.f.ray_query_arrays.iter().any(|(q, _)| q == rq),
                    None => true,
                };
                let c_ok = committed.map_or(true, |c| ty(c) == Ty::BOOL);
                let r_ok = match field {
                    RayQueryField::IntersectionType
                    | RayQueryField::InstanceCustomIndex
                    | RayQueryField::InstanceId
                    | RayQueryField::InstanceSbtOffset
                    | RayQueryField::GeometryIndex
                    | RayQueryField::PrimitiveIndex
                    | RayQueryField::RayFlags => res == Some(Ty::I32),
                    RayQueryField::T | RayQueryField::RayTMin => res == Some(Ty::F32),
                    RayQueryField::Barycentrics => res == Some(Ty::V(Scalar::F32, 2)),
                    RayQueryField::FrontFace | RayQueryField::CandidateAabbOpaque => res == Some(Ty::BOOL),
                    RayQueryField::WorldRayOrigin
                    | RayQueryField::WorldRayDirection
                    | RayQueryField::ObjectRayOrigin
                    | RayQueryField::ObjectRayDirection => res == Some(Ty::V(Scalar::F32, 3)),
                    RayQueryField::ObjectToWorldCol(c) | RayQueryField::WorldToObjectCol(c) => {
                        *c < 4 && res == Some(Ty::V(Scalar::F32, 3))
                    }
                };
                idx_ok && c_ok && r_ok
            }
            Op::TraceRay { accel, ray_flags, cull_mask, sbt_offset, sbt_stride, miss_index, origin, t_min, direction, t_max, .. } => {
                let accel_ok = match accel {
                    AccelTarget::Binding(_, _) => true,
                    AccelTarget::DynamicVa(va) => ty(*va) == Ty::V(Scalar::I32, 2),
                };
                accel_ok
                    && ty(*ray_flags) == Ty::I32
                    && ty(*cull_mask) == Ty::I32
                    && ty(*sbt_offset) == Ty::I32
                    && ty(*sbt_stride) == Ty::I32
                    && ty(*miss_index) == Ty::I32
                    && ty(*origin) == Ty::V(Scalar::F32, 3)
                    && ty(*t_min) == Ty::F32
                    && ty(*direction) == Ty::V(Scalar::F32, 3)
                    && ty(*t_max) == Ty::F32
            }
            Op::ReportIntersection { hit_t, hit_kind } => ty(*hit_t) == Ty::F32 && ty(*hit_kind) == Ty::I32 && res == Some(Ty::BOOL),
            Op::ExecuteCallable { sbt_index, .. } => ty(*sbt_index) == Ty::I32,
            Op::LoadIndexed { set, binding, array_index, offset, .. } => {
                has_desc_array(*set, *binding, DescriptorArrayKind::Buffer)
                    && ty(*array_index) == Ty::I32
                    && ty(*offset) == Ty::I32
                    && res.is_some()
            }
            Op::StoreIndexed { set, binding, array_index, offset, .. } => {
                has_desc_array(*set, *binding, DescriptorArrayKind::Buffer)
                    && ty(*array_index) == Ty::I32
                    && ty(*offset) == Ty::I32
            }
            Op::AtomicIndexed { op, set, binding, array_index, offset, val, .. } => {
                let vt = ty(*val);
                let ty_ok = match op {
                    AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax => vt == Ty::F32,
                    AtomicOp::Exchange => matches!(vt, Ty::I32 | Ty::I64 | Ty::F32),
                    _ => matches!(vt, Ty::I32 | Ty::I64),
                };
                has_desc_array(*set, *binding, DescriptorArrayKind::Buffer)
                    && ty(*array_index) == Ty::I32
                    && ty(*offset) == Ty::I32
                    && ty_ok
                    && res == Some(vt)
            }
            Op::AtomicCompareExchangeIndexed { set, binding, array_index, offset, expected, desired, .. } => {
                let et = ty(*expected);
                has_desc_array(*set, *binding, DescriptorArrayKind::Buffer)
                    && ty(*array_index) == Ty::I32
                    && ty(*offset) == Ty::I32
                    && (et == Ty::I32 || et == Ty::I64)
                    && ty(*desired) == et
                    && res == Some(et)
            }
            Op::ImageSampleIndexed { image, sampler, coord, bias, lod, dref, dim } => {
                let src_ok = match (image, sampler) {
                    (DescriptorSource::Array { set, binding, index, .. }, None) => {
                        has_desc_array(*set, *binding, DescriptorArrayKind::CombinedImageSampler)
                            && ty(*index) == Ty::I32
                    }
                    (img, Some(samp)) => {
                        let img_ok = match img {
                            DescriptorSource::Scalar(..) => true,
                            DescriptorSource::Array { set, binding, index, .. } => {
                                has_desc_array(*set, *binding, DescriptorArrayKind::SampledImage)
                                    && ty(*index) == Ty::I32
                            }
                        };
                        let samp_ok = match samp {
                            DescriptorSource::Scalar(..) => true,
                            DescriptorSource::Array { set, binding, index, .. } => {
                                has_desc_array(*set, *binding, DescriptorArrayKind::Sampler)
                                    && ty(*index) == Ty::I32
                            }
                        };
                        img_ok && samp_ok
                    }
                    (DescriptorSource::Scalar(..), None) => false,
                };
                let res_ok = if dref.is_some() {
                    res == Some(Ty::F32)
                } else {
                    matches!(res, Some(Ty::V(Scalar::F32 | Scalar::I32, 4)))
                };
                src_ok
                    && image_coord_ok(ty(*coord), *dim)
                    && bias.map_or(true, |b| ty(b) == Ty::F32)
                    && lod.map_or(true, |l| ty(l) == Ty::F32)
                    && dref.map_or(true, |d| ty(d) == Ty::F32)
                    && res_ok
            }
            Op::ImageLoadIndexed { set, binding, array_index, coord, lod, sample, .. } => {
                (has_desc_array(*set, *binding, DescriptorArrayKind::StorageImage)
                    || has_desc_array(*set, *binding, DescriptorArrayKind::SampledImage)
                    || has_desc_array(*set, *binding, DescriptorArrayKind::CombinedImageSampler))
                    && ty(*array_index) == Ty::I32
                    && ty(*coord).scalar() == Scalar::I32
                    && lod.map_or(true, |l| ty(l) == Ty::I32)
                    && sample.map_or(true, |s| ty(s) == Ty::I32 && lod.is_none() && (2..=3).contains(&ty(*coord).comps()))
                    && matches!(res, Some(Ty::V(_, 4)))
            }
            Op::ImageStoreIndexed { set, binding, array_index, coord, texel, .. } => {
                has_desc_array(*set, *binding, DescriptorArrayKind::StorageImage)
                    && ty(*array_index) == Ty::I32
                    && ty(*coord).scalar() == Scalar::I32
                    && matches!(ty(*texel), Ty::V(_, 4))
            }
            Op::ImageQuerySizeIndexed { set, binding, array_index, lod, .. } => {
                (has_desc_array(*set, *binding, DescriptorArrayKind::StorageImage)
                    || has_desc_array(*set, *binding, DescriptorArrayKind::SampledImage)
                    || has_desc_array(*set, *binding, DescriptorArrayKind::CombinedImageSampler))
                    && ty(*array_index) == Ty::I32
                    && lod.map_or(true, |l| ty(l) == Ty::I32)
                    && matches!(res, Some(Ty::V(Scalar::I32, _)) | Some(Ty::I32))
            }
            Op::ImageQueryLevelsIndexed { set, binding, array_index, .. } => {
                (has_desc_array(*set, *binding, DescriptorArrayKind::StorageImage)
                    || has_desc_array(*set, *binding, DescriptorArrayKind::SampledImage)
                    || has_desc_array(*set, *binding, DescriptorArrayKind::CombinedImageSampler))
                    && ty(*array_index) == Ty::I32
                    && res == Some(Ty::I32)
            }
            Op::ImageAtomicIndexed { set, binding, array_index, coord, val, dim, .. } => {
                has_desc_array(*set, *binding, DescriptorArrayKind::StorageImage)
                    && !dim.is_subpass()
                    && ty(*array_index) == Ty::I32
                    && ty(*coord).scalar() == Scalar::I32
                    && ty(*val) == Ty::I32
                    && res == Some(Ty::I32)
            }
            Op::ImageAtomicCompareExchangeIndexed { set, binding, array_index, coord, expected, desired, dim, .. } => {
                has_desc_array(*set, *binding, DescriptorArrayKind::StorageImage)
                    && !dim.is_subpass()
                    && ty(*array_index) == Ty::I32
                    && ty(*coord).scalar() == Scalar::I32
                    && ty(*expected) == Ty::I32
                    && ty(*desired) == Ty::I32
                    && res == Some(Ty::I32)
            }
            Op::ArrayLength { set, binding, array_stride, .. } => {
                self.f.buffers.contains(&(*set, *binding))
                    && *array_stride > 0
                    && res == Some(Ty::I32)
            }
            Op::LoadAccelStructVa { set, binding, array_index, .. } => {
                has_desc_array(*set, *binding, DescriptorArrayKind::AccelerationStructure)
                    && ty(*array_index) == Ty::I32
                    && res == Some(Ty::V(Scalar::I32, 2))
            }
            Op::Export(v) => v.len() == self.f.outputs.len() && v.iter().zip(&self.f.outputs).all(|(x, o)| ty(*x) == o.ty),
            Op::Subgroup(o, v) => {
                let data = |t: Ty| matches!(t, Ty::I32 | Ty::F32 | Ty::I64);
                match (o, v.as_slice()) {
                    (SubgroupOp::Elect, []) => res == Some(Ty::BOOL),
                    (SubgroupOp::All | SubgroupOp::Any, [p]) => ty(*p) == Ty::BOOL && res == Some(Ty::BOOL),
                    (SubgroupOp::AllEqual, [x]) => data(ty(*x)) && res == Some(Ty::BOOL),
                    (SubgroupOp::Ballot, [p]) => ty(*p) == Ty::BOOL && res == Some(Ty::I32),
                    (SubgroupOp::BroadcastFirst, [x]) => data(ty(*x)) && res == Some(ty(*x)),
                    (SubgroupOp::Broadcast | SubgroupOp::Shuffle | SubgroupOp::ShuffleXor | SubgroupOp::ShuffleUp | SubgroupOp::ShuffleDown, [x, i]) => {
                        data(ty(*x)) && ty(*i) == Ty::I32 && res == Some(ty(*x))
                    }
                    (SubgroupOp::Rotate, [x, delta]) => {
                        data(ty(*x)) && ty(*delta) == Ty::I32 && res == Some(ty(*x))
                    }
                    (SubgroupOp::Rotate, [x, delta, cs]) => {
                        data(ty(*x)) && ty(*delta) == Ty::I32 && ty(*cs) == Ty::I32 && res == Some(ty(*x))
                    }
                    (SubgroupOp::Reduce(a) | SubgroupOp::InclusiveScan(a) | SubgroupOp::ExclusiveScan(a), [x]) => {
                        let tx = ty(*x);
                        let ty_ok = if a.is_float() { tx == Ty::F32 } else { matches!(tx, Ty::I32 | Ty::I64) };
                        ty_ok && res == Some(tx)
                    }
                    _ => false,
                }
            }
        };
        if ok { Ok(()) } else { bad() }
    }
}

fn ends_with_terminator(r: &Region) -> bool {
    match r.last() {
        Some(Node::Inst(i)) => i.op.is_terminator(),
        _ => false,
    }
}

/// Check `f`: single definition, uses only where defined (structured
/// dominance), terminators in place, and op types.
pub fn verify(f: &Function) -> Result<(), VerifyError> {
    let mut seen_rq = HashSet::new();
    for &(rq, count) in &f.ray_query_arrays {
        if count == 0 || count > 256 {
            return err(format!("ray_query_arrays slot {rq} count {count} out of 1..=256"));
        }
        if !seen_rq.insert(rq) {
            return err(format!("duplicate ray_query_arrays slot {rq}"));
        }
    }
    let mut v = V { f, defined: HashSet::new(), scopes: vec![], loops: vec![] };
    v.region(&f.body, Ctx::Plain)
}

#[cfg(test)]
mod w19_tests {
    use super::*;
    use crate::interp::{checked_image_len, clamp_texel_coord, ImageData};

    fn blank_fn(types: Vec<Ty>, body: Region) -> Function {
        Function {
            name: "test".into(),
            stage: Stage::Compute,
            local_size: [1, 1, 1],
            buffers: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            push_bytes: 0,
            inputs: vec![],
            outputs: vec![],
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            types,
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body,
        }
    }

    #[test]
    fn verify_rejects_out_of_bounds_result_and_loop_param_without_panic() {
        let f_bad_res = blank_fn(
            vec![],
            vec![Node::Inst(Inst {
                result: Some(ValueId(99)),
                op: Op::Const(0),
            })],
        );
        assert!(verify(&f_bad_res).is_err());

        let f_bad_loop = blank_fn(
            vec![Ty::I32],
            vec![
                Node::Inst(Inst { result: Some(ValueId(0)), op: Op::Const(0) }),
                Node::Loop {
                    inits: vec![ValueId(0)],
                    params: vec![ValueId(50)],
                    body: vec![],
                    results: vec![],
                },
            ],
        );
        assert!(verify(&f_bad_loop).is_err());
    }

    #[test]
    fn image_helpers_reject_zero_and_overflow_and_clamp_safely() {
        assert_eq!(checked_image_len(0, 4), None);
        assert_eq!(checked_image_len(4, 0), None);
        assert_eq!(checked_image_len(u32::MAX, 2), None);
        assert_eq!(checked_image_len(8, 4), Some(32));

        assert_eq!(clamp_texel_coord(0, 0), None);
        assert_eq!(clamp_texel_coord(-5, 4), Some(0));
        assert_eq!(clamp_texel_coord(10, 4), Some(3));
        assert_eq!(clamp_texel_coord(i32::MAX, u32::MAX), Some(i32::MAX as u32));

        let empty = ImageData { width: 0, height: 0, depth: 1, texels: vec![] };
        let _ = empty;
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::interp::{checked_image_len, clamp_texel_coord};

    #[kani::proof]
    fn verify_checked_ty_bounds() {
        let types = [Ty::I32, Ty::F32, Ty::BOOL, Ty::I64];
        let count: usize = kani::any();
        kani::assume(count <= types.len());
        let idx: u32 = kani::any();
        let res = crate::checked_ty_in(&types[..count], ValueId(idx));
        assert_eq!(res.is_some(), (idx as usize) < count);
    }

    #[kani::proof]
    fn verify_checked_image_len_no_overflow() {
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        if let Some(len) = checked_image_len(w, h) {
            assert!(w > 0 && h > 0);
            assert_eq!(len as u64, u64::from(w) * u64::from(h));
        }
    }

    #[kani::proof]
    fn verify_clamp_texel_coord_in_bounds() {
        let c: i32 = kani::any();
        let ext: u32 = kani::any();
        match clamp_texel_coord(c, ext) {
            None => { assert_eq!(ext, 0); }
            Some(v) => { assert!(v < ext); }
        }
    }
}
