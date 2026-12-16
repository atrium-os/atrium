//! atrium-gir — the Atrium GPU IR.
//!
//! GIR is the target-independent level of the shader compiler
//! (docs/spec/atrium-gpu-ir.md). It sits between the SPIR-V frontend IR
//! (`atrium-spv-ir`, shared with the CPU backends) and the per-architecture
//! machine layers (`atrium-rdna4-compiler` first).
//!
//! Shape:
//! * SSA values, each with a [`Ty`]. Arithmetic is scalar; vector types only
//!   appear as the data of loads, stores, [`Op::Construct`] and
//!   [`Op::Extract`].
//! * A function body is a tree of [`Node`]s: straight-line [`Node::Inst`]s,
//!   [`Node::If`] and [`Node::Loop`]. Every reconvergence point is explicit.
//!   Values merged by an `if` or carried by a loop are region results and
//!   loop parameters ([`Node::If::results`], [`Node::Loop::params`]), fed by
//!   [`Op::Yield`], [`Op::Continue`] and [`Op::Break`].
//! * Memory is addressed by [`Space`] plus a byte offset value; there are no
//!   raw pointers.
//!
//! The crate holds the data model, a [`verify`] pass, the [`build`]er from
//! the frontend IR, and an [`interp`]reter with real subgroup semantics used
//! as an oracle.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::fmt;

pub mod build;
pub mod interp;
pub mod passes;
pub mod target;
pub mod verify;

/// An SSA value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ValueId(pub u32);

/// Scalar types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scalar {
    /// One bit per invocation.
    Bool,
    /// 8-bit integer; signedness lives in the ops.
    I8,
    /// 16-bit integer; signedness lives in the ops.
    I16,
    /// 32-bit integer; signedness lives in the ops.
    I32,
    /// 64-bit integer; signedness lives in the ops.
    I64,
    /// 16-bit IEEE float.
    F16,
    /// 32-bit IEEE float.
    F32,
}

impl Scalar {
    /// Size of one scalar in memory, in bytes (`bool` is stored as 4 bytes).
    pub fn bytes(self) -> u32 {
        match self {
            Scalar::I8 => 1,
            Scalar::I16 | Scalar::F16 => 2,
            Scalar::Bool | Scalar::I32 | Scalar::F32 => 4,
            Scalar::I64 => 8,
        }
    }
}

/// Value types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Ty {
    /// A scalar.
    S(Scalar),
    /// A vector of 2–4 scalars (memory data only).
    V(Scalar, u8),
}

impl Ty {
    /// `bool`.
    pub const BOOL: Ty = Ty::S(Scalar::Bool);
    /// `i8`.
    pub const I8: Ty = Ty::S(Scalar::I8);
    /// `i16`.
    pub const I16: Ty = Ty::S(Scalar::I16);
    /// `i32`.
    pub const I32: Ty = Ty::S(Scalar::I32);
    /// `i64`.
    pub const I64: Ty = Ty::S(Scalar::I64);
    /// `f16`.
    pub const F16: Ty = Ty::S(Scalar::F16);
    /// `f32`.
    pub const F32: Ty = Ty::S(Scalar::F32);

    /// Number of components (1 for scalars).
    pub fn comps(self) -> usize {
        match self {
            Ty::S(_) => 1,
            Ty::V(_, n) => n as usize,
        }
    }

    /// Element scalar type.
    pub fn scalar(self) -> Scalar {
        match self {
            Ty::S(s) | Ty::V(s, _) => s,
        }
    }

    /// Size in memory, in bytes (`bool` is stored as 4 bytes).
    pub fn bytes(self) -> u32 {
        self.scalar().bytes() * self.comps() as u32
    }
}

/// Where a memory op points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Space {
    /// A storage buffer, by descriptor set and binding.
    Buffer {
        /// Descriptor set.
        set: u32,
        /// Binding.
        binding: u32,
    },
    /// A per-invocation variable (index into [`Function::privates`]).
    Private(u32),
    /// Workgroup-shared memory (LDS on AMD, SLM on Intel).
    Workgroup,
    /// The push-constant block (read-only).
    Push,
    /// A stage input (index into [`Function::inputs`]), read-only; the
    /// offset is a constant byte offset inside it.
    Input(u32),
    /// Ray payload slot (`RayPayloadKHR` / `IncomingRayPayloadKHR`).
    RayPayload(u32),
    /// Hit attribute slot (`HitAttributeKHR`).
    HitAttribute(u32),
    /// Callable data slot (`CallableDataKHR` / `IncomingCallableDataKHR`).
    CallableData(u32),
    /// Shader record buffer (`ShaderRecordBufferKHR`).
    ShaderRecordBuffer,
    /// Physical storage buffer 64-bit GPU virtual address (`PhysicalGlobal` expects `Ty::I64` addr).
    PhysicalGlobal,
}

/// Unary ops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnOp {
    /// Integer negate.
    INeg,
    /// Bitwise (or, on `bool`, logical) not.
    Not,
    /// Float negate.
    FNeg,
    /// Float absolute value.
    FAbs,
    /// Float square root.
    FSqrt,
    /// Round toward −∞.
    FFloor,
    /// Round toward +∞.
    FCeil,
    /// Round toward zero.
    FTrunc,
    /// Count leading zeros.
    Clz,
    /// Reverse bits.
    BitReverse,
}

/// Binary ops. On `bool`, `And`/`Or`/`Xor` are logical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinOp {
    /// Wrapping add.
    IAdd,
    /// Wrapping subtract.
    ISub,
    /// Wrapping multiply (low 32 bits).
    IMul,
    /// Unsigned divide.
    UDiv,
    /// Signed divide.
    SDiv,
    /// Unsigned remainder.
    UMod,
    /// Signed remainder (sign of the dividend).
    SRem,
    /// Bitwise and.
    And,
    /// Bitwise or.
    Or,
    /// Bitwise xor.
    Xor,
    /// Shift left (shift amount taken modulo 32).
    Shl,
    /// Logical shift right.
    LShr,
    /// Arithmetic shift right.
    AShr,
    /// Float add.
    FAdd,
    /// Float subtract.
    FSub,
    /// Float multiply.
    FMul,
    /// Float divide.
    FDiv,
    /// Float minimum.
    FMin,
    /// Float maximum.
    FMax,
}

/// Comparisons (result `bool`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CmpOp {
    /// Integer (or `bool`) equal.
    IEq,
    /// Integer (or `bool`) not equal.
    INe,
    /// Unsigned less than.
    ULt,
    /// Unsigned less or equal.
    ULe,
    /// Signed less than.
    SLt,
    /// Signed less or equal.
    SLe,
    /// Ordered float equal.
    FOEq,
    /// Ordered float not equal.
    FONe,
    /// Ordered float less than.
    FOLt,
    /// Ordered float less or equal.
    FOLe,
    /// Unordered float equal.
    FUEq,
    /// Unordered float not equal.
    FUNe,
    /// Unordered float less than.
    FULt,
    /// Unordered float less or equal.
    FULe,
}

/// Conversions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConvOp {
    /// Signed int → float.
    SToF,
    /// Unsigned int → float.
    UToF,
    /// Float → signed int (toward zero).
    FToS,
    /// Float → unsigned int (toward zero).
    FToU,
    /// `bool` → `i32` (0 or 1).
    BoolToI,
    /// Sign-extend `i32` → `i64`.
    I32ToI64S,
    /// Zero-extend `i32` → `i64`.
    I32ToI64U,
    /// Truncate `i64` → `i32`.
    I64ToI32,
    /// Widen `f16` → `f32`.
    F16ToF32,
    /// Narrow `f32` → `f16`.
    F32ToF16,
    /// Sign-extend narrower integer to wider integer (`i8`/`i16`/`i32` → `i16`/`i32`/`i64`).
    SExt,
    /// Zero-extend narrower integer to wider integer (`i8`/`i16`/`i32` → `i16`/`i32`/`i64`).
    ZExt,
    /// Truncate wider integer to narrower integer (`i64`/`i32`/`i16` → `i32`/`i16`/`i8`).
    Trunc,
}

/// Signedness mode for [`Op::IntDot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntDotKind {
    /// Both inputs signed (`OpSDot` / `OpSDotAccSat`).
    Signed,
    /// Both inputs unsigned (`OpUDot` / `OpUDotAccSat`).
    Unsigned,
    /// First input signed, second input unsigned (`OpSUDot` / `OpSUDotAccSat`).
    SignedUnsigned,
}

/// Atomic read-modify-write ops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AtomicOp {
    /// Add.
    Add,
    /// And.
    And,
    /// Or.
    Or,
    /// Xor.
    Xor,
    /// Signed minimum.
    SMin,
    /// Signed maximum.
    SMax,
    /// Unsigned minimum.
    UMin,
    /// Unsigned maximum.
    UMax,
    /// Exchange.
    Exchange,
    /// 32-bit float add.
    FAdd,
    /// 32-bit float minNum.
    FMin,
    /// 32-bit float maxNum.
    FMax,
}

/// Kind of descriptor held in a descriptor array binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DescriptorArrayKind {
    /// Storage or uniform buffer descriptor array (element stride 8B VA).
    Buffer,
    /// Storage image descriptor array (`SQ_IMG_RSRC`, element stride 32B).
    StorageImage,
    /// Combined image + sampler descriptor array (`SQ_IMG_RSRC` + `SQ_IMG_SAMP`, 48B).
    CombinedImageSampler,
    /// Sampled-only image descriptor array (`SQ_IMG_RSRC`, 32B).
    SampledImage,
    /// Sampler descriptor array (`SQ_IMG_SAMP`, 16B).
    Sampler,
    /// Acceleration structure descriptor array (8B TLAS GPU VA per slot).
    AccelerationStructure,
}

/// Acceleration structure reference for `RayQueryInitialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccelTarget {
    /// Statically bound acceleration structure descriptor `(set, binding)`.
    Binding(u32, u32),
    /// Dynamic 64-bit TLAS GPU virtual address passed as `vec2<i32>` `(lo, hi)`.
    DynamicVa(ValueId),
}

/// Declaration of a descriptor array binding on [`Function`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DescriptorArrayDecl {
    /// Descriptor set.
    pub set: u32,
    /// Binding index within the set.
    pub binding: u32,
    /// Descriptor kind.
    pub kind: DescriptorArrayKind,
    /// Known upper bound for sized arrays (`OpTypeArray`), `None` for runtime arrays.
    pub max_count: Option<u32>,
}

/// Source of a descriptor in an indexed image sample operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DescriptorSource {
    /// Scalar (non-indexed) descriptor binding `(set, binding)`.
    Scalar(u32, u32),
    /// Descriptor indexed from a descriptor array binding.
    Array {
        /// Descriptor set.
        set: u32,
        /// Binding index within the set.
        binding: u32,
        /// Element index (`i32` / `u32`).
        index: ValueId,
        /// True when dynamically non-uniform across lanes.
        non_uniform: bool,
    },
}

impl DescriptorSource {
    fn index_id(&self) -> Option<ValueId> {
        match self {
            DescriptorSource::Scalar(..) => None,
            DescriptorSource::Array { index, .. } => Some(*index),
        }
    }

    fn index_id_mut(&mut self) -> Option<&mut ValueId> {
        match self {
            DescriptorSource::Scalar(..) => None,
            DescriptorSource::Array { index, .. } => Some(index),
        }
    }
}

/// Texture dimensionality for image sampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageDim {
    /// 1D texture.
    Dim1D,
    /// 1D texture array.
    Dim1DArray,
    /// 2D texture.
    Dim2D,
    /// 2D texture array.
    Dim2DArray,
    /// 3D texture.
    Dim3D,
    /// Cube map texture.
    Cube,
    /// Cube map array texture.
    CubeArray,
    /// Subpass input attachment (`Dim = SubpassData`, `MS = 0`, fragment stage only).
    SubpassData,
    /// Multisampled subpass input attachment (`Dim = SubpassData`, `MS = 1`, fragment stage only).
    SubpassDataMs,
}

impl ImageDim {
    /// Returns `true` for subpass input attachment dimensionalities
    /// (`SubpassData` and `SubpassDataMs`).
    pub const fn is_subpass(self) -> bool {
        matches!(self, Self::SubpassData | Self::SubpassDataMs)
    }
}

/// Shader inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Builtin {
    /// `gl_GlobalInvocationID` (`vec3<i32>`).
    GlobalId,
    /// `gl_LocalInvocationID` (`vec3<i32>`).
    LocalId,
    /// `gl_WorkGroupID` (`vec3<i32>`).
    WorkgroupId,
    /// `gl_NumWorkGroups` (`vec3<i32>`).
    NumWorkgroups,
    /// `gl_LocalInvocationIndex` (`i32`).
    LocalIndex,
    /// `gl_SubgroupSize` (`i32`): [`SUBGROUP_SIZE`].
    SubgroupSize,
    /// `gl_SubgroupInvocationID` (`i32`): the local index modulo the
    /// subgroup size.
    SubgroupLocalId,
    /// `gl_SubgroupID` (`i32`): the local index divided by the subgroup
    /// size.
    SubgroupId,
    /// `gl_NumSubgroups` (`i32`).
    NumSubgroups,
    /// `gl_VertexIndex` (`i32`, vertex stage): includes the draw's first
    /// vertex (or the index buffer's value plus the vertex offset).
    VertexIndex,
    /// `gl_InstanceIndex` (`i32`, vertex stage): includes the first
    /// instance.
    InstanceIndex,
    /// `gl_BaseVertex` (`i32`, vertex stage).
    BaseVertex,
    /// `gl_BaseInstance` (`i32`, vertex stage).
    BaseInstance,
    /// `gl_DrawIndex` (`i32`, vertex stage).
    DrawIndex,
    /// `gl_FragCoord` (`vec4<f32>`, fragment stage): window x, y, depth
    /// z and 1/w.
    FragCoord,
    /// `gl_HelperInvocation` (`bool`, fragment stage).
    HelperInvocation,
    /// `gl_FrontFacing` (`i32` 0 or 1, fragment stage).
    FrontFacing,
    /// `gl_PrimitiveID` (`i32`, fragment stage).
    PrimitiveId,
    /// `gl_ViewIndex` (`i32`, vertex/fragment stage, multiview).
    ViewIndex,
    /// `gl_LaunchIDEXT` (`vec3<i32>`, ray tracing).
    LaunchId,
    /// `gl_LaunchSizeEXT` (`vec3<i32>`, ray tracing).
    LaunchSize,
    /// `gl_WorldRayOriginEXT` (`vec3<f32>`, ray tracing).
    WorldRayOrigin,
    /// `gl_WorldRayDirectionEXT` (`vec3<f32>`, ray tracing).
    WorldRayDirection,
    /// `gl_ObjectRayOriginEXT` (`vec3<f32>`, ray tracing).
    ObjectRayOrigin,
    /// `gl_ObjectRayDirectionEXT` (`vec3<f32>`, ray tracing).
    ObjectRayDirection,
    /// `gl_RayTminEXT` (`f32`, ray tracing).
    RayTmin,
    /// `gl_RayTmaxEXT` / `gl_HitTEXT` (`f32`, ray tracing).
    RayTmax,
    /// `gl_InstanceCustomIndexEXT` (`i32`, ray tracing).
    InstanceCustomIndex,
    /// `gl_InstanceID` (`i32`, ray tracing).
    InstanceId,
    /// `gl_HitKindEXT` (`i32`, ray tracing).
    HitKind,
    /// `gl_IncomingRayFlagsEXT` (`i32`, ray tracing).
    IncomingRayFlags,
    /// `gl_CullMaskEXT` (`i32`, ray tracing).
    CullMask,
    /// `gl_RayGeometryIndexEXT` (`i32`, ray tracing).
    RayGeometryIndex,
    /// Column `0..4` of `gl_ObjectToWorldEXT` (`vec3<f32>`, ray tracing).
    ObjectToWorldCol(u8),
    /// Column `0..4` of `gl_WorldToObjectEXT` (`vec3<f32>`, ray tracing).
    WorldToObjectCol(u8),
}

/// Shader stage of a [`Function`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    /// A compute kernel.
    Compute,
    /// A vertex shader (one invocation per vertex).
    Vertex,
    /// A fragment shader (one invocation per covered pixel or sample).
    Fragment,
    /// A ray generation shader (`RayGenerationKHR`).
    RayGeneration,
    /// A closest-hit shader (`ClosestHitKHR`).
    ClosestHit,
    /// A miss shader (`MissKHR`).
    Miss,
    /// An any-hit shader (`AnyHitKHR`).
    AnyHit,
    /// An intersection shader (`IntersectionKHR`).
    Intersection,
    /// A callable shader (`CallableKHR`).
    Callable,
}

/// How a fragment input is interpolated across the primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Interp {
    /// Perspective-correct.
    Smooth,
    /// Linear in screen space.
    NoPerspective,
    /// The provoking vertex's value.
    Flat,
}

/// A stage input: a vertex attribute (vertex stage) or an interpolated
/// varying (fragment stage).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Input {
    /// `layout(location = N)`.
    pub location: u32,
    /// Its type (scalar or vector).
    pub ty: Ty,
    /// Interpolation (fragment stage).
    pub interp: Interp,
}

/// What a stage output feeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputKind {
    /// `gl_Position` (`vec4<f32>`).
    Position,
    /// `gl_PointSize` (`f32`).
    PointSize,
    /// A varying (vertex stage) or colour attachment (fragment stage) at
    /// `layout(location = N)`.
    Location(u32),
    /// `gl_FragDepth` (`f32`).
    FragDepth,
    /// `gl_SampleMask[0]` (`i32` / `u32`).
    SampleMask,
}

/// A stage output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Output {
    /// Where it goes.
    pub kind: OutputKind,
    /// Its type (scalar or vector).
    pub ty: Ty,
}

/// Subgroup size. Subgroups are consecutive runs of this many invocations
/// in local-index order (the last one may be partial). Fixed at 32 for
/// now: RDNA wave32. A per-target value comes with the first wave64 or
/// SIMD16 target.
pub const SUBGROUP_SIZE: u32 = 32;

/// Arithmetic of a subgroup reduction or scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GroupArith {
    /// Wrapping add (identity 0).
    IAdd,
    /// Float add (identity 0.0).
    FAdd,
    /// Wrapping multiply (identity 1).
    IMul,
    /// Float multiply (identity 1.0).
    FMul,
    /// Signed minimum (identity `i32::MAX`).
    SMin,
    /// Unsigned minimum (identity `u32::MAX`).
    UMin,
    /// Float minimum (identity +inf).
    FMin,
    /// Signed maximum (identity `i32::MIN`).
    SMax,
    /// Unsigned maximum (identity 0).
    UMax,
    /// Float maximum (identity -inf).
    FMax,
    /// Bitwise and (identity all ones).
    And,
    /// Bitwise or (identity 0).
    Or,
    /// Bitwise xor (identity 0).
    Xor,
}

impl GroupArith {
    /// The identity element's bits.
    pub fn identity(self) -> u32 {
        match self {
            GroupArith::IAdd | GroupArith::UMax | GroupArith::Or | GroupArith::Xor => 0,
            GroupArith::FAdd => 0.0f32.to_bits(),
            GroupArith::IMul => 1,
            GroupArith::FMul => 1.0f32.to_bits(),
            GroupArith::SMin => i32::MAX as u32,
            GroupArith::UMin | GroupArith::And => u32::MAX,
            GroupArith::FMin => f32::INFINITY.to_bits(),
            GroupArith::SMax => i32::MIN as u32,
            GroupArith::FMax => f32::NEG_INFINITY.to_bits(),
        }
    }

    /// True for the float ops.
    pub fn is_float(self) -> bool {
        matches!(self, GroupArith::FAdd | GroupArith::FMul | GroupArith::FMin | GroupArith::FMax)
    }

    /// `a op b` on raw bits.
    pub fn apply(self, a: u32, b: u32) -> u32 {
        let (x, y) = (f32::from_bits(a), f32::from_bits(b));
        match self {
            GroupArith::IAdd => a.wrapping_add(b),
            GroupArith::FAdd => (x + y).to_bits(),
            GroupArith::IMul => a.wrapping_mul(b),
            GroupArith::FMul => (x * y).to_bits(),
            GroupArith::SMin => (a as i32).min(b as i32) as u32,
            GroupArith::UMin => a.min(b),
            GroupArith::FMin => x.min(y).to_bits(),
            GroupArith::SMax => (a as i32).max(b as i32) as u32,
            GroupArith::UMax => a.max(b),
            GroupArith::FMax => x.max(y).to_bits(),
            GroupArith::And => a & b,
            GroupArith::Or => a | b,
            GroupArith::Xor => a ^ b,
        }
    }
}

/// Subgroup operations. Each acts on the *active* invocations of the
/// executing invocation's subgroup (those in the current control-flow
/// mask). Data operands are scalar `i32` or `f32` unless noted; the
/// builder scalarises vectors and turns `bool` data into `i32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubgroupOp {
    /// `() -> bool`: true in the lowest active invocation.
    Elect,
    /// `(bool) -> bool`: true in every active invocation.
    All,
    /// `(bool) -> bool`: true in some active invocation.
    Any,
    /// `(x) -> bool`: `x` has the same bits in every active invocation.
    AllEqual,
    /// `(bool) -> i32`: bit `i` set when invocation `i` is active and true.
    Ballot,
    /// `(x, id) -> x` from invocation `id` (dynamically uniform, active).
    Broadcast,
    /// `(x) -> x` from the lowest active invocation.
    BroadcastFirst,
    /// `(x, id) -> x` from invocation `id`.
    Shuffle,
    /// `(x, m) -> x` from invocation `self ^ m`.
    ShuffleXor,
    /// `(x, d) -> x` from invocation `self - d`.
    ShuffleUp,
    /// `(x, d) -> x` from invocation `self + d`.
    ShuffleDown,
    /// `(x, delta[, cluster_size]) -> x` rotated within wave or cluster.
    Rotate,
    /// `(x) -> x`: reduction over the active invocations in id order.
    Reduce(GroupArith),
    /// `(x) -> x`: inclusive prefix in id order.
    InclusiveScan(GroupArith),
    /// `(x) -> x`: exclusive prefix in id order (identity in the lowest).
    ExclusiveScan(GroupArith),
}

/// Screen-space derivative op (fragment stage, 2x2 quad).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DerivOp {
    /// `dFdx(x)`.
    DPdx,
    /// `dFdy(x)`.
    DPdy,
    /// `abs(dFdx(x)) + abs(dFdy(x))`.
    Fwidth,
}

/// Field queried by [`Op::RayQueryGet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RayQueryField {
    /// Committed / candidate intersection type (`u32`: 0=none, 1=triangle/generated, 2=AABB).
    IntersectionType,
    /// Hit distance `t` (`f32`).
    T,
    /// Instance custom index (`i32`).
    InstanceCustomIndex,
    /// Instance id (`i32`).
    InstanceId,
    /// Instance SBT offset (`i32`).
    InstanceSbtOffset,
    /// Geometry index (`i32`).
    GeometryIndex,
    /// Primitive index (`i32`).
    PrimitiveIndex,
    /// Triangle barycentric coordinates (`vec2<f32>`).
    Barycentrics,
    /// Front-face hit (`bool`).
    FrontFace,
    /// Candidate AABB opaque (`bool`).
    CandidateAabbOpaque,
    /// World-space ray origin (`vec3<f32>`).
    WorldRayOrigin,
    /// World-space ray direction (`vec3<f32>`).
    WorldRayDirection,
    /// Ray `t_min` (`f32`).
    RayTMin,
    /// Ray flags (`i32`).
    RayFlags,
    /// Object-space ray origin (`vec3<f32>`).
    ObjectRayOrigin,
    /// Object-space ray direction (`vec3<f32>`).
    ObjectRayDirection,
    /// Column `0..4` of `ObjectToWorld` (`mat4x3` column -> `vec3<f32>`).
    ObjectToWorldCol(u8),
    /// Column `0..4` of `WorldToObject` (`mat4x3` column -> `vec3<f32>`).
    WorldToObjectCol(u8),
}

/// An instruction.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Op {
    /// A constant: raw bits of a scalar (`bool`: 0 or 1; `f16`: low 16 bits).
    Const(u32),
    /// A 64-bit integer constant.
    ConstI64(u64),
    /// Unary op.
    Un(UnOp, ValueId),
    /// Binary op.
    Bin(BinOp, ValueId, ValueId),
    /// Integer dot product (`SPV_KHR_integer_dot_product`).
    IntDot {
        /// Signedness / saturation mode.
        kind: IntDotKind,
        /// First input (vector or packed 4x8-bit 32-bit int).
        a: ValueId,
        /// Second input (vector or packed 4x8-bit 32-bit int).
        b: ValueId,
        /// Optional accumulator for saturating `*AccSat`.
        acc: Option<ValueId>,
        /// True when `a` and `b` are packed 4x8-bit 32-bit integers.
        packed: bool,
    },
    /// Fused multiply-add `a * b + c` (f32).
    Fma(ValueId, ValueId, ValueId),
    /// Comparison.
    Cmp(CmpOp, ValueId, ValueId),
    /// `cond ? t : f`.
    Select(ValueId, ValueId, ValueId),
    /// Conversion.
    Conv(ConvOp, ValueId),
    /// Reinterpret the bits as the result type (same component count).
    Bitcast(ValueId),
    /// Build a vector from scalars.
    Construct(Vec<ValueId>),
    /// Component of a vector.
    Extract(ValueId, u8),
    /// Shader input.
    Builtin(Builtin),
    /// Load the result type from `space` at byte offset `offset` (an `i32`).
    Load(Space, ValueId),
    /// Store `value` to `space` at byte offset `offset`.
    Store(Space, ValueId, ValueId),
    /// Atomic RMW on a 32-bit word; the result is the old value.
    Atomic(AtomicOp, Space, ValueId, ValueId),
    /// Atomic compare-exchange on a 32-bit word (`offset`, `expected`, `desired`);
    /// writes `desired` if `*ptr == expected`, returns the old value.
    AtomicCompareExchange(Space, ValueId, ValueId, ValueId),
    /// Workgroup execution and memory barrier.
    Barrier,
    /// Memory-only fence (device/workgroup scope without execution barrier).
    MemoryBarrier,
    /// Read the 64-bit GPU/subgroup clock (`OpReadClockKHR` -> `Ty::I64`).
    ReadClock {
        /// True for device scope, false for subgroup scope.
        device_scope: bool,
    },
    /// Subgroup operation. Depends on which invocations are active, so it
    /// is never merged or moved across control flow; unused ones are
    /// removed.
    Subgroup(SubgroupOp, Vec<ValueId>),
    /// End an `if` arm, giving the arm's values for [`Node::If::results`].
    Yield(Vec<ValueId>),
    /// Next iteration of the innermost loop with these parameter values.
    Continue(Vec<ValueId>),
    /// Leave the innermost loop with these result values.
    Break(Vec<ValueId>),
    /// Set the stage outputs ([`Function::outputs`], one value of each
    /// output's type, in order) of the active invocations.
    Export(Vec<ValueId>),
    /// End the invocation.
    Return,
    /// Fragment discard (`OpKill` / `OpTerminateInvocation`): kills lane and stops execution.
    Discard,
    /// Fragment demote (`OpDemoteToHelperInvocation`): marks lane as helper, keeps executing for derivatives.
    Demote,
    /// Screen-space derivative (`f32 -> f32`).
    Deriv(DerivOp, ValueId),
    /// Sample an image with implicit LOD (`(image, sampler, coord) -> vec4<f32>`).
    ImageSample {
        /// Image binding `(set, binding)`.
        image: (u32, u32),
        /// Sampler binding `(set, binding)`.
        sampler: (u32, u32),
        /// Normalized coordinate (`vec2<f32>` / `vec3<f32>`).
        coord: ValueId,
        /// Texture dimensionality.
        dim: ImageDim,
    },
    /// Sample an image with implicit LOD and bias (`(image, sampler, coord, bias) -> vec4<f32>`).
    ImageSampleBias {
        /// Image binding `(set, binding)`.
        image: (u32, u32),
        /// Sampler binding `(set, binding)`.
        sampler: (u32, u32),
        /// Normalized coordinate (`vec2<f32>` / `vec3<f32>`).
        coord: ValueId,
        /// Mip bias (`f32`).
        bias: ValueId,
        /// Texture dimensionality.
        dim: ImageDim,
    },
    /// Sample an image with explicit LOD (`(image, sampler, coord, lod) -> vec4<f32>`).
    ImageSampleLod {
        /// Image binding `(set, binding)`.
        image: (u32, u32),
        /// Sampler binding `(set, binding)`.
        sampler: (u32, u32),
        /// Normalized coordinate.
        coord: ValueId,
        /// Explicit mip level (`f32`).
        lod: ValueId,
        /// Texture dimensionality.
        dim: ImageDim,
    },
    /// Gather 4 texels of one component at LOD 0 (`(image, sampler, coord, component) -> vec4`).
    ImageGather {
        /// Image binding `(set, binding)`.
        image: (u32, u32),
        /// Sampler binding `(set, binding)`.
        sampler: (u32, u32),
        /// Normalized coordinate (`vec2<f32>` / `vec3<f32>`).
        coord: ValueId,
        /// Channel index (`0..4`).
        component: u8,
        /// Texture dimensionality.
        dim: ImageDim,
    },
    /// Depth-comparison sample (`(image, sampler, coord, dref[, lod]) -> f32`).
    ImageSampleDref {
        /// Image binding `(set, binding)`.
        image: (u32, u32),
        /// Comparison sampler binding `(set, binding)`.
        sampler: (u32, u32),
        /// Normalized coordinate (`vec2<f32>` / `vec3<f32>`).
        coord: ValueId,
        /// Depth reference (`f32`).
        dref: ValueId,
        /// Optional explicit mip level (`f32`).
        lod: Option<ValueId>,
        /// Texture dimensionality.
        dim: ImageDim,
    },
    /// Unfiltered texel load (`(image, coord, lod, sample) -> vec4`).
    ImageLoad {
        /// Image binding `(set, binding)`.
        image: (u32, u32),
        /// Integer texel coordinate (`vec2<i32>` / `vec3<i32>`), or relative offset for `SubpassData`.
        coord: ValueId,
        /// Optional mip level (`i32`).
        lod: Option<ValueId>,
        /// Optional multisample sample index (`i32`).
        sample: Option<ValueId>,
        /// Image dimensionality (`SubpassData` for input attachments).
        dim: ImageDim,
    },
    /// Storage image store (`(image, coord, texel)`).
    ImageStore {
        /// Image binding `(set, binding)`.
        image: (u32, u32),
        /// Integer texel coordinate (`i32` / `ivec2` / `ivec3`).
        coord: ValueId,
        /// Texel value (`vec4`).
        texel: ValueId,
        /// Image dimensionality.
        dim: ImageDim,
    },
    /// Atomic read-modify-write on a storage image texel (`R32_UINT` / `R32_SINT`).
    ImageAtomic {
        /// Atomic op.
        op: AtomicOp,
        /// Storage image `(set, binding)`.
        image: (u32, u32),
        /// Integer texel coordinate (`i32` / `ivec2` / `ivec3`).
        coord: ValueId,
        /// Operand value (`i32`).
        val: ValueId,
        /// Image dimensionality (`1D`, `2D`, `3D`, `2DArray`, `Cube`).
        dim: ImageDim,
    },
    /// Atomic compare-exchange on a storage image texel (`R32_UINT` / `R32_SINT`).
    ImageAtomicCompareExchange {
        /// Storage image `(set, binding)`.
        image: (u32, u32),
        /// Integer texel coordinate (`i32` / `ivec2` / `ivec3`).
        coord: ValueId,
        /// Expected value (`i32`).
        expected: ValueId,
        /// Desired replacement value (`i32`).
        desired: ValueId,
        /// Image dimensionality (`1D`, `2D`, `3D`, `2DArray`, `Cube`).
        dim: ImageDim,
    },
    /// Query image dimensions (`(image, lod) -> vec2<i32>/vec3<i32>`).
    ImageQuerySize {
        /// Image binding `(set, binding)`.
        image: (u32, u32),
        /// Optional mip level (`i32`).
        lod: Option<ValueId>,
    },
    /// Query accessible mipmap levels (`image -> i32`).
    ImageQueryLevels {
        /// Image binding `(set, binding)`.
        image: (u32, u32),
    },
    /// Initialize a ray query object (`rq` is the `Private` variable / slot id).
    RayQueryInitialize {
        /// Ray query slot id.
        rq: u32,
        /// Dynamic element index when addressing a `rayQueryEXT[]` array.
        rq_index: Option<ValueId>,
        /// Acceleration structure target: static binding or dynamic 64-bit TLAS VA (`vec2<i32>`).
        accel: AccelTarget,
        /// Ray flags (`i32`).
        ray_flags: ValueId,
        /// Cull mask (`i32`).
        cull_mask: ValueId,
        /// Ray origin (`vec3<f32>`).
        origin: ValueId,
        /// Minimum extent (`f32`).
        t_min: ValueId,
        /// Ray direction (`vec3<f32>`).
        direction: ValueId,
        /// Maximum extent (`f32`).
        t_max: ValueId,
    },
    /// Advance ray query traversal (`bool`).
    RayQueryProceed {
        /// Ray query slot id.
        rq: u32,
        /// Dynamic element index when addressing a `rayQueryEXT[]` array.
        rq_index: Option<ValueId>,
    },
    /// Terminate ray query traversal.
    RayQueryTerminate {
        /// Ray query slot id.
        rq: u32,
        /// Dynamic element index when addressing a `rayQueryEXT[]` array.
        rq_index: Option<ValueId>,
    },
    /// Generate a procedural intersection candidate.
    RayQueryGenerateIntersection {
        /// Ray query slot id.
        rq: u32,
        /// Dynamic element index when addressing a `rayQueryEXT[]` array.
        rq_index: Option<ValueId>,
        /// Candidate hit distance (`f32`).
        hit_t: ValueId,
    },
    /// Confirm a candidate intersection as committed.
    RayQueryConfirmIntersection {
        /// Ray query slot id.
        rq: u32,
        /// Dynamic element index when addressing a `rayQueryEXT[]` array.
        rq_index: Option<ValueId>,
    },
    /// Read a field from a ray query object.
    RayQueryGet {
        /// Ray query slot id.
        rq: u32,
        /// Dynamic element index when addressing a `rayQueryEXT[]` array.
        rq_index: Option<ValueId>,
        /// Field to query.
        field: RayQueryField,
        /// Whether to query committed (`Some(true)`) or candidate (`Some(false)`), or `None`.
        committed: Option<ValueId>,
    },
    /// Trace a ray through an acceleration structure (ray-tracing pipeline).
    TraceRay {
        /// Acceleration structure target: static binding or dynamic 64-bit TLAS VA (`vec2<i32>`).
        accel: AccelTarget,
        /// Ray flags (`i32`).
        ray_flags: ValueId,
        /// Cull mask (`i32`).
        cull_mask: ValueId,
        /// SBT offset (`i32`).
        sbt_offset: ValueId,
        /// SBT stride (`i32`).
        sbt_stride: ValueId,
        /// Miss shader index (`i32`).
        miss_index: ValueId,
        /// Ray origin (`vec3<f32>`).
        origin: ValueId,
        /// Minimum extent (`f32`).
        t_min: ValueId,
        /// Ray direction (`vec3<f32>`).
        direction: ValueId,
        /// Maximum extent (`f32`).
        t_max: ValueId,
        /// Ray payload slot id.
        payload: u32,
    },
    /// Report an intersection from an intersection shader (`bool`).
    ReportIntersection {
        /// Hit distance (`f32`).
        hit_t: ValueId,
        /// Hit kind (`i32`).
        hit_kind: ValueId,
    },
    /// Ignore candidate intersection in an any-hit shader.
    IgnoreIntersection,
    /// Terminate ray traversal in an any-hit shader.
    TerminateRay,
    /// Execute a callable shader via SBT index.
    ExecuteCallable {
        /// SBT callable index (`i32`).
        sbt_index: ValueId,
        /// Callable data slot id.
        callable_data: u32,
    },
    /// Indexed buffer load (`(set, binding, array_index, offset) -> val`).
    LoadIndexed {
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
        /// Byte offset within the selected buffer (`i32`).
        offset: ValueId,
    },
    /// Indexed buffer store (`(set, binding, array_index, offset, val)`).
    StoreIndexed {
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
        /// Byte offset within the selected buffer (`i32`).
        offset: ValueId,
        /// Value to store.
        val: ValueId,
    },
    /// Indexed buffer atomic RMW (`(op, set, binding, array_index, offset, val) -> old`).
    AtomicIndexed {
        /// Atomic operation.
        op: AtomicOp,
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
        /// Byte offset within the selected buffer (`i32`).
        offset: ValueId,
        /// Operand value (`i32`).
        val: ValueId,
    },
    /// Indexed buffer atomic compare-exchange (`(set, binding, array_index, offset, expected, desired) -> old`).
    AtomicCompareExchangeIndexed {
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
        /// Byte offset within the selected buffer (`i32`).
        offset: ValueId,
        /// Expected old value (`i32`).
        expected: ValueId,
        /// Desired new value (`i32`).
        desired: ValueId,
    },
    /// Indexed texture sample (combined image+sampler array, or separate image/sampler arrays).
    ImageSampleIndexed {
        /// Image descriptor source (`CombinedImageSampler` when `sampler` is `None`, or `SampledImage`/`Scalar`).
        image: DescriptorSource,
        /// Sampler descriptor source (`None` for combined image-sampler arrays).
        sampler: Option<DescriptorSource>,
        /// Normalized coordinate (`f32` / `vec2<f32>` / `vec3<f32>`).
        coord: ValueId,
        /// Optional LOD bias (`f32`).
        bias: Option<ValueId>,
        /// Optional explicit mip level (`f32`).
        lod: Option<ValueId>,
        /// Optional depth reference (`f32`).
        dref: Option<ValueId>,
        /// Texture dimensionality.
        dim: ImageDim,
    },
    /// Unfiltered texel load from a storage/sampled image array.
    ImageLoadIndexed {
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
        /// Integer texel coordinate (`i32` / `ivec2` / `ivec3`).
        coord: ValueId,
        /// Optional mip level (`i32`).
        lod: Option<ValueId>,
        /// Optional multisample sample index (`i32`).
        sample: Option<ValueId>,
        /// Image dimensionality.
        dim: ImageDim,
    },
    /// Storage image store into an image array.
    ImageStoreIndexed {
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
        /// Integer texel coordinate (`i32` / `ivec2` / `ivec3`).
        coord: ValueId,
        /// Texel value (`vec4`).
        texel: ValueId,
        /// Image dimensionality.
        dim: ImageDim,
    },
    /// Query image dimensions from an image array.
    ImageQuerySizeIndexed {
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
        /// Optional mip level (`i32`).
        lod: Option<ValueId>,
    },
    /// Query accessible mipmap levels from an image array.
    ImageQueryLevelsIndexed {
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
    },
    /// Atomic read-modify-write on a storage image array texel (`R32_UINT` / `R32_SINT`).
    ImageAtomicIndexed {
        /// Atomic op.
        op: AtomicOp,
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
        /// Integer texel coordinate (`i32` / `ivec2` / `ivec3`).
        coord: ValueId,
        /// Operand value (`i32`).
        val: ValueId,
        /// Image dimensionality (`1D`, `2D`, `3D`, `2DArray`, `Cube`).
        dim: ImageDim,
    },
    /// Atomic compare-exchange on a storage image array texel (`R32_UINT` / `R32_SINT`).
    ImageAtomicCompareExchangeIndexed {
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
        /// Integer texel coordinate (`i32` / `ivec2` / `ivec3`).
        coord: ValueId,
        /// Expected value (`i32`).
        expected: ValueId,
        /// Desired replacement value (`i32`).
        desired: ValueId,
        /// Image dimensionality (`1D`, `2D`, `3D`, `2DArray`, `Cube`).
        dim: ImageDim,
    },
    /// Element count of a trailing runtime-sized array in a storage buffer (`OpArrayLength`).
    ArrayLength {
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Byte offset of the runtime-array member from the start of the bound buffer range.
        member_offset: u32,
        /// Stride of each array element in bytes (`> 0`).
        array_stride: u32,
    },
    /// Load 64-bit TLAS GPU VA (`vec2<i32>`) from an indexed acceleration structure descriptor array.
    LoadAccelStructVa {
        /// Descriptor set.
        set: u32,
        /// Binding index.
        binding: u32,
        /// Descriptor array index (`i32`).
        array_index: ValueId,
        /// True when `NonUniform` across subgroup lanes.
        non_uniform: bool,
    },
}

impl Op {
    /// True for ops that end a region.
    pub fn is_terminator(&self) -> bool {
        matches!(
            self,
            Op::Yield(_)
                | Op::Continue(_)
                | Op::Break(_)
                | Op::Return
                | Op::Discard
                | Op::IgnoreIntersection
                | Op::TerminateRay
        )
    }

    /// Values this op reads.
    pub fn operands(&self) -> Vec<ValueId> {
        match self {
            Op::Const(_)
            | Op::ConstI64(_)
            | Op::Builtin(_)
            | Op::Barrier
            | Op::MemoryBarrier
            | Op::ReadClock { .. }
            | Op::Return
            | Op::Discard
            | Op::Demote
            | Op::IgnoreIntersection
            | Op::TerminateRay
            | Op::ImageQueryLevels { .. }
            | Op::ArrayLength { .. } => vec![],
            Op::RayQueryProceed { rq_index, .. }
            | Op::RayQueryTerminate { rq_index, .. }
            | Op::RayQueryConfirmIntersection { rq_index, .. } => rq_index.iter().copied().collect(),
            Op::ImageQuerySize { lod, .. } => lod.iter().copied().collect(),
            Op::RayQueryGet { rq_index, committed, .. } => {
                let mut v = Vec::new();
                v.extend(rq_index);
                v.extend(committed);
                v
            }
            Op::Un(_, a)
            | Op::Conv(_, a)
            | Op::Bitcast(a)
            | Op::Extract(a, _)
            | Op::Load(_, a)
            | Op::Deriv(_, a)
            | Op::ImageSample { coord: a, .. }
            | Op::ImageGather { coord: a, .. }
            | Op::ExecuteCallable { sbt_index: a, .. } => vec![*a],
            Op::RayQueryGenerateIntersection { rq_index, hit_t, .. } => {
                let mut v = vec![*hit_t];
                v.extend(rq_index);
                v
            }
            Op::ImageLoad { coord: a, lod, sample, .. } => {
                let mut v = vec![*a];
                v.extend(lod);
                v.extend(sample);
                v
            }
            Op::Bin(_, a, b)
            | Op::Cmp(_, a, b)
            | Op::Store(_, a, b)
            | Op::Atomic(_, _, a, b)
            | Op::ImageSampleBias { coord: a, bias: b, .. }
            | Op::ImageSampleLod { coord: a, lod: b, .. }
            | Op::ImageStore { coord: a, texel: b, .. }
            | Op::ImageAtomic { coord: a, val: b, .. }
            | Op::ReportIntersection { hit_t: a, hit_kind: b } => vec![*a, *b],
            Op::ImageAtomicCompareExchange { coord, expected, desired, .. } => vec![*coord, *expected, *desired],
            Op::ImageSampleDref { coord, dref, lod, .. } => {
                let mut v = vec![*coord, *dref];
                v.extend(lod);
                v
            }
            Op::Fma(a, b, c) | Op::Select(a, b, c) | Op::AtomicCompareExchange(_, a, b, c) => vec![*a, *b, *c],
            Op::IntDot { a, b, acc, .. } => {
                let mut v = vec![*a, *b];
                v.extend(acc);
                v
            }
            Op::RayQueryInitialize { rq_index, accel, ray_flags, cull_mask, origin, t_min, direction, t_max, .. } => {
                let mut v = vec![*ray_flags, *cull_mask, *origin, *t_min, *direction, *t_max];
                v.extend(rq_index);
                if let AccelTarget::DynamicVa(va) = accel {
                    v.push(*va);
                }
                v
            }
            Op::TraceRay { accel, ray_flags, cull_mask, sbt_offset, sbt_stride, miss_index, origin, t_min, direction, t_max, .. } => {
                let mut v = vec![*ray_flags, *cull_mask, *sbt_offset, *sbt_stride, *miss_index, *origin, *t_min, *direction, *t_max];
                if let AccelTarget::DynamicVa(va) = accel {
                    v.push(*va);
                }
                v
            }
            Op::LoadIndexed { array_index, offset, .. } => vec![*array_index, *offset],
            Op::StoreIndexed { array_index, offset, val, .. } => vec![*array_index, *offset, *val],
            Op::AtomicIndexed { array_index, offset, val, .. } => vec![*array_index, *offset, *val],
            Op::AtomicCompareExchangeIndexed { array_index, offset, expected, desired, .. } => {
                vec![*array_index, *offset, *expected, *desired]
            }
            Op::ImageSampleIndexed { image, sampler, coord, bias, lod, dref, .. } => {
                let mut v = vec![];
                if let Some(idx) = image.index_id() {
                    v.push(idx);
                }
                if let Some(s) = sampler.as_ref().and_then(DescriptorSource::index_id) {
                    v.push(s);
                }
                v.push(*coord);
                v.extend(bias);
                v.extend(lod);
                v.extend(dref);
                v
            }
            Op::ImageLoadIndexed { array_index, coord, lod, sample, .. } => {
                let mut v = vec![*array_index, *coord];
                v.extend(lod);
                v.extend(sample);
                v
            }
            Op::ImageStoreIndexed { array_index, coord, texel, .. } => vec![*array_index, *coord, *texel],
            Op::ImageQuerySizeIndexed { array_index, lod, .. } => {
                let mut v = vec![*array_index];
                v.extend(lod);
                v
            }
            Op::ImageQueryLevelsIndexed { array_index, .. }
            | Op::LoadAccelStructVa { array_index, .. } => vec![*array_index],
            Op::ImageAtomicIndexed { array_index, coord, val, .. } => {
                vec![*array_index, *coord, *val]
            }
            Op::ImageAtomicCompareExchangeIndexed { array_index, coord, expected, desired, .. } => {
                vec![*array_index, *coord, *expected, *desired]
            }
            Op::Construct(v) | Op::Yield(v) | Op::Continue(v) | Op::Break(v) | Op::Subgroup(_, v) | Op::Export(v) => v.clone(),
        }
    }
}

impl Op {
    /// Mutable references to the values this op reads.
    pub fn operands_mut(&mut self) -> Vec<&mut ValueId> {
        match self {
            Op::Const(_)
            | Op::ConstI64(_)
            | Op::Builtin(_)
            | Op::Barrier
            | Op::MemoryBarrier
            | Op::ReadClock { .. }
            | Op::Return
            | Op::Discard
            | Op::Demote
            | Op::IgnoreIntersection
            | Op::TerminateRay
            | Op::ImageQueryLevels { .. }
            | Op::ArrayLength { .. } => vec![],
            Op::RayQueryProceed { rq_index, .. }
            | Op::RayQueryTerminate { rq_index, .. }
            | Op::RayQueryConfirmIntersection { rq_index, .. } => rq_index.iter_mut().collect(),
            Op::ImageQuerySize { lod, .. } => lod.iter_mut().collect(),
            Op::RayQueryGet { rq_index, committed, .. } => {
                let mut v = Vec::new();
                v.extend(rq_index.iter_mut());
                v.extend(committed.iter_mut());
                v
            }
            Op::Un(_, a)
            | Op::Conv(_, a)
            | Op::Bitcast(a)
            | Op::Extract(a, _)
            | Op::Load(_, a)
            | Op::Deriv(_, a)
            | Op::ImageSample { coord: a, .. }
            | Op::ImageGather { coord: a, .. }
            | Op::ExecuteCallable { sbt_index: a, .. } => vec![a],
            Op::RayQueryGenerateIntersection { rq_index, hit_t, .. } => {
                let mut v = vec![hit_t];
                v.extend(rq_index.iter_mut());
                v
            }
            Op::ImageLoad { coord: a, lod, sample, .. } => {
                let mut v = vec![a];
                v.extend(lod.iter_mut());
                v.extend(sample.iter_mut());
                v
            }
            Op::Bin(_, a, b)
            | Op::Cmp(_, a, b)
            | Op::Store(_, a, b)
            | Op::Atomic(_, _, a, b)
            | Op::ImageSampleBias { coord: a, bias: b, .. }
            | Op::ImageSampleLod { coord: a, lod: b, .. }
            | Op::ImageStore { coord: a, texel: b, .. }
            | Op::ImageAtomic { coord: a, val: b, .. }
            | Op::ReportIntersection { hit_t: a, hit_kind: b } => vec![a, b],
            Op::ImageAtomicCompareExchange { coord, expected, desired, .. } => vec![coord, expected, desired],
            Op::ImageSampleDref { coord, dref, lod, .. } => {
                let mut v = vec![coord, dref];
                v.extend(lod.iter_mut());
                v
            }
            Op::Fma(a, b, c) | Op::Select(a, b, c) | Op::AtomicCompareExchange(_, a, b, c) => vec![a, b, c],
            Op::IntDot { a, b, acc, .. } => {
                let mut v = vec![a, b];
                v.extend(acc.iter_mut());
                v
            }
            Op::RayQueryInitialize { rq_index, accel, ray_flags, cull_mask, origin, t_min, direction, t_max, .. } => {
                let mut v = vec![ray_flags, cull_mask, origin, t_min, direction, t_max];
                v.extend(rq_index.iter_mut());
                if let AccelTarget::DynamicVa(va) = accel {
                    v.push(va);
                }
                v
            }
            Op::TraceRay { accel, ray_flags, cull_mask, sbt_offset, sbt_stride, miss_index, origin, t_min, direction, t_max, .. } => {
                let mut v = vec![ray_flags, cull_mask, sbt_offset, sbt_stride, miss_index, origin, t_min, direction, t_max];
                if let AccelTarget::DynamicVa(va) = accel {
                    v.push(va);
                }
                v
            }
            Op::LoadIndexed { array_index, offset, .. } => vec![array_index, offset],
            Op::StoreIndexed { array_index, offset, val, .. } => vec![array_index, offset, val],
            Op::AtomicIndexed { array_index, offset, val, .. } => vec![array_index, offset, val],
            Op::AtomicCompareExchangeIndexed { array_index, offset, expected, desired, .. } => {
                vec![array_index, offset, expected, desired]
            }
            Op::ImageSampleIndexed { image, sampler, coord, bias, lod, dref, .. } => {
                let mut v = vec![];
                if let Some(idx) = image.index_id_mut() {
                    v.push(idx);
                }
                if let Some(s) = sampler.as_mut().and_then(DescriptorSource::index_id_mut) {
                    v.push(s);
                }
                v.push(coord);
                v.extend(bias.iter_mut());
                v.extend(lod.iter_mut());
                v.extend(dref.iter_mut());
                v
            }
            Op::ImageLoadIndexed { array_index, coord, lod, sample, .. } => {
                let mut v = vec![array_index, coord];
                v.extend(lod.iter_mut());
                v.extend(sample.iter_mut());
                v
            }
            Op::ImageStoreIndexed { array_index, coord, texel, .. } => vec![array_index, coord, texel],
            Op::ImageQuerySizeIndexed { array_index, lod, .. } => {
                let mut v = vec![array_index];
                v.extend(lod.iter_mut());
                v
            }
            Op::ImageQueryLevelsIndexed { array_index, .. }
            | Op::LoadAccelStructVa { array_index, .. } => vec![array_index],
            Op::ImageAtomicIndexed { array_index, coord, val, .. } => {
                vec![array_index, coord, val]
            }
            Op::ImageAtomicCompareExchangeIndexed { array_index, coord, expected, desired, .. } => {
                vec![array_index, coord, expected, desired]
            }
            Op::Construct(v) | Op::Yield(v) | Op::Continue(v) | Op::Break(v) | Op::Subgroup(_, v) | Op::Export(v) => v.iter_mut().collect(),
        }
    }

    /// True for ops without side effects, which may be removed when unused
    /// or merged when identical.
    pub fn is_pure(&self) -> bool {
        matches!(self, Op::Const(_) | Op::ConstI64(_) | Op::Un(..) | Op::Bin(..) | Op::IntDot { .. }
            | Op::Fma(..) | Op::Cmp(..) | Op::Select(..)
            | Op::Conv(..) | Op::Bitcast(_) | Op::Construct(_) | Op::Extract(..) | Op::Builtin(_) | Op::ImageQuerySize { .. }
            | Op::ImageQueryLevels { .. }
            | Op::ArrayLength { .. })
    }
}

/// One instruction and its result.
#[derive(Debug, Clone, PartialEq)]
pub struct Inst {
    /// Result value, if the op produces one.
    pub result: Option<ValueId>,
    /// The op.
    pub op: Op,
}

/// A region: a sequence of nodes.
pub type Region = Vec<Node>;

/// A node of the region tree.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// One instruction.
    Inst(Inst),
    /// Two-way branch that reconverges after the node.
    If {
        /// Condition (`bool`).
        cond: ValueId,
        /// Taken when `cond` is true.
        then: Region,
        /// Taken when `cond` is false.
        els: Region,
        /// Values defined after the node, fed by each arm's `Yield`.
        results: Vec<ValueId>,
    },
    /// A loop. The body runs until every invocation has left by `Break`
    /// or `Return`. Falling off the end of the body is `Continue` with no
    /// values (only allowed when there are no parameters).
    Loop {
        /// Initial values of `params`.
        inits: Vec<ValueId>,
        /// Values defined at the top of the body.
        params: Vec<ValueId>,
        /// The body.
        body: Region,
        /// Values defined after the node, fed by `Break`.
        results: Vec<ValueId>,
    },
}

/// True if control never leaves `r` by falling off its end: it ends in
/// `continue`, `break` or `return`, or in an `if` whose arms both never fall.
/// (`yield` falls through to the `if`'s merge.)
pub fn never_falls(r: &Region) -> bool {
    match r.last() {
        Some(Node::Inst(i)) => matches!(
            i.op,
            Op::Continue(_)
                | Op::Break(_)
                | Op::Return
                | Op::Discard
                | Op::IgnoreIntersection
                | Op::TerminateRay
        ),
        Some(Node::If { then, els, .. }) => never_falls(then) && never_falls(els),
        _ => false,
    }
}

/// A shader in GIR.
#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    /// Entry-point name.
    pub name: String,
    /// Shader stage.
    pub stage: Stage,
    /// Stage inputs, read with [`Space::Input`] (graphics stages).
    pub inputs: Vec<Input>,
    /// Stage outputs, set by [`Op::Export`] (graphics stages).
    pub outputs: Vec<Output>,
    /// Workgroup size.
    pub local_size: [u32; 3],
    /// Type of every value, indexed by `ValueId.0`.
    pub types: Vec<Ty>,
    /// Size in bytes of each private variable.
    pub privates: Vec<u32>,
    /// Workgroup-shared memory size in bytes.
    pub workgroup_bytes: u32,
    /// Storage buffers the kernel uses, as (set, binding).
    pub buffers: Vec<(u32, u32)>,
    /// Size of the push-constant block in bytes (0 if none).
    pub push_bytes: u32,
    /// Descriptor array bindings declared by this function.
    pub descriptor_arrays: Vec<DescriptorArrayDecl>,
    /// Dynamically-indexed ray query arrays `(rq_slot, element_count)`.
    pub ray_query_arrays: Vec<(u32, u32)>,
    /// Slot index of the `IncomingRayPayloadKHR` variable, if declared by SPIR-V.
    pub incoming_ray_payload: Option<u32>,
    /// Slot index of the `IncomingCallableDataKHR` variable, if declared by SPIR-V.
    pub incoming_callable_data: Option<u32>,
    /// True when built from SPIR-V (distinguishes explicit incoming vs outgoing RT storage classes
    /// from hand-constructed GIR unit tests).
    pub has_explicit_rt_storage_classes: bool,
    /// The body.
    pub body: Region,
}

/// Look up `v` in a flat value-type table, returning `None` if out of range.
pub(crate) fn checked_ty_in(types: &[Ty], v: ValueId) -> Option<Ty> {
    types.get(v.0 as usize).copied()
}

impl Function {
    /// Type of a value, or `None` if `v` is out of range.
    pub fn checked_ty(&self, v: ValueId) -> Option<Ty> {
        checked_ty_in(&self.types, v)
    }

    /// Type of a value.
    pub fn ty(&self, v: ValueId) -> Ty {
        self.types[v.0 as usize]
    }

    /// Allocate a new value of type `ty`.
    pub fn new_value(&mut self, ty: Ty) -> ValueId {
        self.types.push(ty);
        ValueId(self.types.len() as u32 - 1)
    }

    /// Image `(set, binding)` pairs referenced in this function, sorted & deduplicated.
    pub fn images(&self) -> Vec<(u32, u32)> {
        let mut out = vec![];
        collect_region_bindings(&self.body, &mut out, &mut vec![], &mut vec![]);
        out.sort();
        out.dedup();
        out
    }

    /// Sampler `(set, binding)` pairs referenced in this function, sorted & deduplicated.
    pub fn samplers(&self) -> Vec<(u32, u32)> {
        let mut out = vec![];
        collect_region_bindings(&self.body, &mut vec![], &mut out, &mut vec![]);
        out.sort();
        out.dedup();
        out
    }

    /// Acceleration structure `(set, binding)` pairs referenced in this function, sorted & deduplicated.
    pub fn accel_structs(&self) -> Vec<(u32, u32)> {
        let mut out = vec![];
        collect_region_bindings(&self.body, &mut vec![], &mut vec![], &mut out);
        out.sort();
        out.dedup();
        out
    }
}

fn collect_region_bindings(
    r: &Region,
    images: &mut Vec<(u32, u32)>,
    samplers: &mut Vec<(u32, u32)>,
    accels: &mut Vec<(u32, u32)>,
) {
    for n in r {
        match n {
            Node::Inst(i) => match &i.op {
                Op::ImageSample { image, sampler, .. }
                | Op::ImageSampleBias { image, sampler, .. }
                | Op::ImageSampleLod { image, sampler, .. }
                | Op::ImageGather { image, sampler, .. }
                | Op::ImageSampleDref { image, sampler, .. } => {
                    images.push(*image);
                    samplers.push(*sampler);
                }
                Op::ImageLoad { image, .. }
                | Op::ImageStore { image, .. }
                | Op::ImageAtomic { image, .. }
                | Op::ImageAtomicCompareExchange { image, .. }
                | Op::ImageQuerySize { image, .. }
                | Op::ImageQueryLevels { image } => {
                    images.push(*image);
                }
                Op::RayQueryInitialize { accel, .. } => {
                    if let AccelTarget::Binding(s, b) = *accel {
                        accels.push((s, b));
                    }
                }
                Op::TraceRay { accel, .. } => {
                    if let AccelTarget::Binding(s, b) = *accel {
                        accels.push((s, b));
                    }
                }
                Op::ImageSampleIndexed { image, sampler, .. } => {
                    if let DescriptorSource::Scalar(s, b) = image {
                        images.push((*s, *b));
                    }
                    if let Some(DescriptorSource::Scalar(s, b)) = sampler {
                        samplers.push((*s, *b));
                    }
                }
                _ => {}
            },
            Node::If { then, els, .. } => {
                collect_region_bindings(then, images, samplers, accels);
                collect_region_bindings(els, images, samplers, accels);
            }
            Node::Loop { body, .. } => collect_region_bindings(body, images, samplers, accels),
        }
    }
}

// ── Printing ────────────────────────────────────────────────────

impl fmt::Display for ValueId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "%{}", self.0)
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = |s: Scalar| match s {
            Scalar::Bool => "bool",
            Scalar::I8 => "i8",
            Scalar::I16 => "i16",
            Scalar::I32 => "i32",
            Scalar::I64 => "i64",
            Scalar::F16 => "f16",
            Scalar::F32 => "f32",
        };
        match self {
            Ty::S(x) => write!(f, "{}", s(*x)),
            Ty::V(x, n) => write!(f, "vec{n}<{}>", s(*x)),
        }
    }
}

fn list(v: &[ValueId]) -> String {
    v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ")
}

impl Function {
    fn print_region(&self, r: &Region, depth: usize, out: &mut String) {
        let pad = "  ".repeat(depth);
        for n in r {
            match n {
                Node::Inst(i) => {
                    out.push_str(&pad);
                    if let Some(v) = i.result {
                        out.push_str(&format!("{v}: {} = ", self.ty(v)));
                    }
                    let body = match &i.op {
                        Op::Const(b) => match i.result.map(|v| self.ty(v)) {
                            Some(Ty::S(Scalar::F32)) => format!("const {:?}", f32::from_bits(*b)),
                            Some(Ty::S(Scalar::F16)) => format!("const_f16 {:#06x}", *b & 0xffff),
                            _ => format!("const {}", *b as i32),
                        },
                        Op::ConstI64(b) => format!("const_i64 {b:#x}"),
                        Op::Un(o, a) => format!("{o:?} {a}"),
                        Op::Bin(o, a, b) => format!("{o:?} {a}, {b}"),
                        Op::IntDot { kind, a, b, acc, packed } => {
                            format!("int_dot.{kind:?} packed={packed} {a}, {b}, acc={acc:?}")
                        }
                        Op::Fma(a, b, c) => format!("fma {a}, {b}, {c}"),
                        Op::Cmp(o, a, b) => format!("cmp.{o:?} {a}, {b}"),
                        Op::Select(c, a, b) => format!("select {c}, {a}, {b}"),
                        Op::Conv(o, a) => format!("{o:?} {a}"),
                        Op::Bitcast(a) => format!("bitcast {a}"),
                        Op::Construct(v) => format!("construct {}", list(v)),
                        Op::Extract(a, i) => format!("extract {a}[{i}]"),
                        Op::Builtin(b) => format!("builtin {b:?}"),
                        Op::Load(s, o) => format!("load {s:?} + {o}"),
                        Op::Store(s, o, v) => format!("store {s:?} + {o}, {v}"),
                        Op::Atomic(a, s, o, v) => format!("atomic.{a:?} {s:?} + {o}, {v}"),
                        Op::AtomicCompareExchange(s, o, e, d) => format!("atomic.cmpxchg {s:?} + {o}, {e}, {d}"),
                        Op::Barrier => "barrier".into(),
                        Op::MemoryBarrier => "mem_barrier".into(),
                        Op::ReadClock { device_scope } => {
                            if *device_scope { "read_clock.device".into() } else { "read_clock.subgroup".into() }
                        }
                        Op::Subgroup(o, v) => format!("subgroup.{o:?} {}", list(v)),
                        Op::Export(v) => format!("export {}", list(v)),
                        Op::Yield(v) => format!("yield {}", list(v)),
                        Op::Continue(v) => format!("continue {}", list(v)),
                        Op::Break(v) => format!("break {}", list(v)),
                        Op::Return => "return".into(),
                        Op::Discard => "discard".into(),
                        Op::Demote => "demote".into(),
                        Op::Deriv(d, a) => format!("{d:?} {a}"),
                        Op::ImageSample { image, sampler, coord, dim } => format!("image_sample.{dim:?} {image:?} {sampler:?} {coord}"),
                        Op::ImageSampleBias { image, sampler, coord, bias, dim } => format!("image_sample_bias.{dim:?} {image:?} {sampler:?} {coord}, bias={bias}"),
                        Op::ImageSampleLod { image, sampler, coord, lod, dim } => format!("image_sample_lod.{dim:?} {image:?} {sampler:?} {coord}, {lod}"),
                        Op::ImageGather { image, sampler, coord, component, dim } => format!("image_gather.{dim:?} {image:?} {sampler:?} {coord}, comp={component}"),
                        Op::ImageSampleDref { image, sampler, coord, dref, lod, dim } => format!("image_sample_dref.{dim:?} {image:?} {sampler:?} {coord}, dref={dref} lod={lod:?}"),
                        Op::ImageLoad { image, coord, lod, sample, dim } => format!("image_load.{dim:?} {image:?} {coord} lod={lod:?} sample={sample:?}"),
                        Op::ImageStore { image, coord, texel, dim } => format!("image_store.{dim:?} {image:?} {coord}, {texel}"),
                        Op::ImageAtomic { op, image, coord, val, dim } => format!("image_atomic.{op:?}.{dim:?} {image:?} {coord}, {val}"),
                        Op::ImageAtomicCompareExchange { image, coord, expected, desired, dim } => format!("image_atomic.cmpxchg.{dim:?} {image:?} {coord}, {expected}, {desired}"),
                        Op::ImageQuerySize { image, lod } => format!("image_query_size {image:?} lod={lod:?}"),
                        Op::ImageQueryLevels { image } => format!("image_query_levels {image:?}"),
                        Op::RayQueryInitialize { rq, rq_index, accel, origin, t_min, direction, t_max, .. } => {
                            format!("rq_init rq{rq}{rq_index:?} {accel:?} {origin}..{t_min} {direction}..{t_max}")
                        }
                        Op::RayQueryProceed { rq, rq_index } => format!("rq_proceed rq{rq}{rq_index:?}"),
                        Op::RayQueryTerminate { rq, rq_index } => format!("rq_terminate rq{rq}{rq_index:?}"),
                        Op::RayQueryGenerateIntersection { rq, rq_index, hit_t } => format!("rq_gen_isect rq{rq}{rq_index:?} {hit_t}"),
                        Op::RayQueryConfirmIntersection { rq, rq_index } => format!("rq_confirm rq{rq}{rq_index:?}"),
                        Op::RayQueryGet { rq, rq_index, field, committed } => format!("rq_get rq{rq}{rq_index:?} {field:?} {committed:?}"),
                        Op::TraceRay { accel, origin, direction, payload, .. } => {
                            format!("trace_ray {accel:?} {origin} {direction} payload={payload}")
                        }
                        Op::ReportIntersection { hit_t, hit_kind } => format!("report_isect {hit_t} {hit_kind}"),
                        Op::IgnoreIntersection => "ignore_isect".into(),
                        Op::TerminateRay => "terminate_ray".into(),
                        Op::ExecuteCallable { sbt_index, callable_data } => format!("exec_callable {sbt_index} data={callable_data}"),
                        Op::LoadIndexed { set, binding, array_index, non_uniform, offset } => {
                            format!("load_idx ({set}, {binding})[{array_index} nu={non_uniform}] + {offset}")
                        }
                        Op::StoreIndexed { set, binding, array_index, non_uniform, offset, val } => {
                            format!("store_idx ({set}, {binding})[{array_index} nu={non_uniform}] + {offset}, {val}")
                        }
                        Op::AtomicIndexed { op, set, binding, array_index, non_uniform, offset, val } => {
                            format!("atomic_idx.{op:?} ({set}, {binding})[{array_index} nu={non_uniform}] + {offset}, {val}")
                        }
                        Op::AtomicCompareExchangeIndexed { set, binding, array_index, non_uniform, offset, expected, desired } => {
                            format!("atomic_idx.cmpxchg ({set}, {binding})[{array_index} nu={non_uniform}] + {offset}, {expected}, {desired}")
                        }
                        Op::ImageSampleIndexed { image, sampler, coord, bias, lod, dref, dim } => {
                            format!("image_sample_idx.{dim:?} {image:?} {sampler:?} {coord} bias={bias:?} lod={lod:?} dref={dref:?}")
                        }
                        Op::ImageLoadIndexed { set, binding, array_index, non_uniform, coord, lod, sample, dim } => {
                            format!("image_load_idx.{dim:?} ({set}, {binding})[{array_index} nu={non_uniform}] {coord} lod={lod:?} sample={sample:?}")
                        }
                        Op::ImageStoreIndexed { set, binding, array_index, non_uniform, coord, texel, dim } => {
                            format!("image_store_idx.{dim:?} ({set}, {binding})[{array_index} nu={non_uniform}] {coord}, {texel}")
                        }
                        Op::ImageQuerySizeIndexed { set, binding, array_index, non_uniform, lod } => {
                            format!("image_query_size_idx ({set}, {binding})[{array_index} nu={non_uniform}] lod={lod:?}")
                        }
                        Op::ImageQueryLevelsIndexed { set, binding, array_index, non_uniform } => {
                            format!("image_query_levels_idx ({set}, {binding})[{array_index} nu={non_uniform}]")
                        }
                        Op::ImageAtomicIndexed { op, set, binding, array_index, non_uniform, coord, val, dim } => {
                            format!("image_atomic_idx.{op:?}.{dim:?} ({set}, {binding})[{array_index} nu={non_uniform}] {coord}, {val}")
                        }
                        Op::ImageAtomicCompareExchangeIndexed { set, binding, array_index, non_uniform, coord, expected, desired, dim } => {
                            format!("image_atomic_idx.cmpxchg.{dim:?} ({set}, {binding})[{array_index} nu={non_uniform}] {coord}, {expected}, {desired}")
                        }
                        Op::ArrayLength { set, binding, member_offset, array_stride } => {
                            format!("array_length ({set}, {binding}) + {member_offset} / {array_stride}")
                        }
                        Op::LoadAccelStructVa { set, binding, array_index, non_uniform } => {
                            format!("load_accel_va ({set}, {binding})[{array_index} nu={non_uniform}]")
                        }
                    };
                    out.push_str(&body);
                    out.push('\n');
                }
                Node::If { cond, then, els, results } => {
                    let res = if results.is_empty() { String::new() } else { format!("{} = ", list(results)) };
                    out.push_str(&format!("{pad}{res}if {cond} {{\n"));
                    self.print_region(then, depth + 1, out);
                    out.push_str(&format!("{pad}}} else {{\n"));
                    self.print_region(els, depth + 1, out);
                    out.push_str(&format!("{pad}}}\n"));
                }
                Node::Loop { inits, params, body, results } => {
                    let res = if results.is_empty() { String::new() } else { format!("{} = ", list(results)) };
                    out.push_str(&format!("{pad}{res}loop ({}) = ({}) {{\n", list(params), list(inits)));
                    self.print_region(body, depth + 1, out);
                    out.push_str(&format!("{pad}}}\n"));
                }
            }
        }
    }
}

impl fmt::Display for Function {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut s = format!(
            "{:?} {} local_size({}, {}, {}) buffers {:?} push {}B privates {:?} workgroup {}B\n",
            self.stage, self.name, self.local_size[0], self.local_size[1], self.local_size[2],
            self.buffers, self.push_bytes, self.privates, self.workgroup_bytes
        );
        self.print_region(&self.body, 1, &mut s);
        f.write_str(&s)
    }
}
