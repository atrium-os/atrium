//! atrium-spv-ir — SSA IR for the tier-2 software Vulkan renderer.
//!
//! This crate defines the IR that sits between
//! `atrium-spv-frontend` (SPIR-V parser + SSA constructor +
//! structured-CFG recoverer) and the production backends
//! (`atrium-spv-backend-bespoke`, `atrium-spv-backend-cranelift`).
//! The test-only `atrium-spv-tests::interpreter` consumes the
//! same IR as the differential-test oracle.
//!
//! # Spec references
//!
//! - [`docs/spec/tier2-renderer.md`] §5 — IR design
//! - [`docs/spec/tier2-shader-codegen-constraints.md`] §B — IR
//!   invariants that every pass must preserve
//!
//! # Status
//!
//! **Phase 0 v0b skeleton.** Types only, no methods, no
//! validation, no construction helpers, no Display. The
//! frontend lands the constructors (phase 1); the validator
//! lands alongside the first backend (phase 2/3); helpers
//! get added when the frontend / backends concretely need
//! them. Resist building speculative API surface.
//!
//! # Shape at a glance
//!
//! ```text
//!   Module
//!     entry_points: [EntryPoint]
//!     functions:    [Function]
//!     uniforms:     [UniformBinding]
//!     push_constants_size: u32
//!     vertex_inputs: [VertexInput]    // vertex stage only
//!     varyings:     [Varying]         // between stages
//!
//!   Function
//!     name: String
//!     stage: ShaderStage
//!     entry_block: BlockId
//!     blocks: { BlockId -> Block }
//!     params: [Value]
//!     return_type: Type
//!
//!   Block
//!     id: BlockId
//!     kind: BlockKind                 // Linear / IfHeader / LoopHeader / SwitchHeader / Merge
//!     insts: [Inst]                   // terminator is the last element
//!
//!   Inst
//!     op: Op                          // ~80 variants; the bulk of the IR
//!     result: Option<Value>
//!     source_spirv_offset: u32        // for the PC-map sidecar (constraint A2)
//!
//!   Value = ValueId + Type            // dense per-function SSA ids
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::HashMap;

// ── Identifiers ─────────────────────────────────────────────────

/// Dense per-function SSA value identifier.
///
/// Values are unique within a `Function`. The frontend assigns
/// these sequentially during SSA construction. Pass rewrites
/// preserve uniqueness — when an op is replaced, the
/// replacement gets a fresh id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValueId(pub u32);

/// Dense per-function basic-block identifier.
///
/// `BlockId(0)` is conventionally the entry block by frontend
/// construction, but no consumer should rely on that — read
/// `Function::entry_block` instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockId(pub u32);

// ── Types ───────────────────────────────────────────────────────

/// The IR's type system.
///
/// Numeric types match SPIR-V's directly. Vector types stay
/// first-class through to instruction selection (constraint
/// B2) — passes do not lower them to per-lane scalars early.
/// Pointer types carry a storage class indicating which flat
/// block they index into (constraint B5).
///
/// Notably:
/// - `Bool` exists as a distinct type for readability but the
///   bespoke + Cranelift backends treat it identically to
///   `I32` per constraint B4 (0/1 convention). The interpreter
///   may use a native bool internally.
/// - `Vec3` is stored in vec4 lanes on the backends; the high
///   lane is undefined (constraint B3). Don't dereference it.
/// - No `Mat*` type today; SPIR-V matrices are lowered to
///   N vec4s by the frontend. Add `Mat` as a first-class type
///   if codegen-side patterns prove it's worth the complexity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    /// Function return type only.
    Void,
    /// 0/1 with i32 backing per constraint B4.
    Bool,
    /// Signed 8-bit integer.
    I8,
    /// Unsigned 8-bit integer.
    U8,
    /// Signed 16-bit integer.
    I16,
    /// Unsigned 16-bit integer.
    U16,
    /// Signed 32-bit integer.
    I32,
    /// Unsigned 32-bit integer.
    U32,
    /// Signed 64-bit integer.
    I64,
    /// Unsigned 64-bit integer.
    U64,
    /// IEEE 754 binary16.
    F16,
    /// IEEE 754 binary32.
    F32,
    /// IEEE 754 binary64. Rarely used; backends may reject.
    F64,
    /// Two-lane vector.
    Vec2(VecElement),
    /// Three-lane vector. High lane undefined per constraint B3.
    Vec3(VecElement),
    /// Four-lane vector.
    Vec4(VecElement),
    /// 2×2 matrix, column-major.
    Mat2(VecElement),
    /// 2×3 matrix (2 columns × 3 rows), column-major.
    Mat2x3(VecElement),
    /// 2×4 matrix (2 columns × 4 rows), column-major.
    Mat2x4(VecElement),
    /// 3×2 matrix (3 columns × 2 rows), column-major.
    Mat3x2(VecElement),
    /// 3×3 matrix, column-major.
    Mat3(VecElement),
    /// 3×4 matrix (3 columns × 4 rows), column-major (SPIR-V's
    /// `OpTypeMatrix (OpTypeVector elem 4) 3`), used by Vulkan ray tracing
    /// `ObjectToWorld3x4EXT` / `WorldToObject3x4EXT` transforms.
    Mat3x4(VecElement),
    /// 4×2 matrix (4 columns × 2 rows), column-major.
    Mat4x2(VecElement),
    /// 4×3 matrix (4 columns × 3 rows), column-major (SPIR-V's
    /// `OpTypeMatrix (OpTypeVector elem 3) 4`), used by Vulkan ray tracing
    /// `ObjectToWorld` / `WorldToObject` transforms.
    Mat4x3(VecElement),
    /// 4×4 matrix, column-major (SPIR-V's
    /// `OpTypeMatrix (OpTypeVector elem 4) 4`). Backends
    /// lower a `Mat4` value into four column vec4s; the
    /// matrix never has its own register file.
    Mat4(VecElement),
    /// Typed offset into a flat storage block. Box keeps Type
    /// finite-sized.
    Pointer(StorageClass, Box<Type>),
    /// Opaque image handle. Lowered to a runtime descriptor by
    /// the backend; never directly addressed.
    Image(ImageDimensionality),
    /// Opaque sampler handle. Same as `Image`.
    Sampler,
    /// Combined image+sampler. SPIR-V's
    /// `OpTypeSampledImage`.
    SampledImage(ImageDimensionality),
    /// Opaque acceleration structure handle (`OpTypeAccelerationStructureKHR`).
    AccelerationStructure,
    /// Opaque ray query object (`OpTypeRayQueryKHR`).
    RayQuery,
}

impl Type {
    /// If `self` is a matrix type, returns `(cols, rows, elem)`.
    pub fn matrix_shape(&self) -> Option<(u8, u8, VecElement)> {
        match *self {
            Type::Mat2(e) => Some((2, 2, e)),
            Type::Mat2x3(e) => Some((2, 3, e)),
            Type::Mat2x4(e) => Some((2, 4, e)),
            Type::Mat3x2(e) => Some((3, 2, e)),
            Type::Mat3(e) => Some((3, 3, e)),
            Type::Mat3x4(e) => Some((3, 4, e)),
            Type::Mat4x2(e) => Some((4, 2, e)),
            Type::Mat4x3(e) => Some((4, 3, e)),
            Type::Mat4(e) => Some((4, 4, e)),
            _ => None,
        }
    }

    /// Construct a matrix `Type` from `(cols, rows, elem)` for `2..=4`.
    pub fn matrix(cols: u8, rows: u8, elem: VecElement) -> Option<Self> {
        match (cols, rows) {
            (2, 2) => Some(Type::Mat2(elem)),
            (2, 3) => Some(Type::Mat2x3(elem)),
            (2, 4) => Some(Type::Mat2x4(elem)),
            (3, 2) => Some(Type::Mat3x2(elem)),
            (3, 3) => Some(Type::Mat3(elem)),
            (3, 4) => Some(Type::Mat3x4(elem)),
            (4, 2) => Some(Type::Mat4x2(elem)),
            (4, 3) => Some(Type::Mat4x3(elem)),
            (4, 4) => Some(Type::Mat4(elem)),
            _ => None,
        }
    }

    /// Column vector `Type` for a matrix type.
    pub fn matrix_col_type(&self) -> Option<Self> {
        let (_, rows, e) = self.matrix_shape()?;
        match rows {
            2 => Some(Type::Vec2(e)),
            3 => Some(Type::Vec3(e)),
            4 => Some(Type::Vec4(e)),
            _ => None,
        }
    }

    /// If `self` is a vector type (`Vec2`/`Vec3`/`Vec4`), returns `(lanes, element)`.
    pub const fn vector_lanes_and_elem(&self) -> Option<(u8, VecElement)> {
        match *self {
            Type::Vec2(e) => Some((2, e)),
            Type::Vec3(e) => Some((3, e)),
            Type::Vec4(e) => Some((4, e)),
            _ => None,
        }
    }

    /// Construct a vector `Type` from `(lanes, elem)` for `2..=4`.
    pub const fn vector(lanes: u8, elem: VecElement) -> Option<Self> {
        match lanes {
            2 => Some(Type::Vec2(elem)),
            3 => Some(Type::Vec3(elem)),
            4 => Some(Type::Vec4(elem)),
            _ => None,
        }
    }

    /// True if `self` is a scalar integer type (including `Bool`).
    pub const fn is_int(&self) -> bool {
        matches!(
            self,
            Type::Bool
                | Type::I8
                | Type::U8
                | Type::I16
                | Type::U16
                | Type::I32
                | Type::U32
                | Type::I64
                | Type::U64
        )
    }
}

impl VecElement {
    /// Convert a vector lane element type to its corresponding scalar `Type`.
    pub const fn scalar_type(self) -> Type {
        match self {
            VecElement::F16 => Type::F16,
            VecElement::F32 => Type::F32,
            VecElement::F64 => Type::F64,
            VecElement::I8 => Type::I8,
            VecElement::U8 => Type::U8,
            VecElement::I16 => Type::I16,
            VecElement::U16 => Type::U16,
            VecElement::I32 => Type::I32,
            VecElement::U32 => Type::U32,
            VecElement::I64 => Type::I64,
            VecElement::U64 => Type::U64,
        }
    }
}

/// Scalar element type for vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VecElement {
    /// 16-bit float lane.
    F16,
    /// 32-bit float lane.
    F32,
    /// 64-bit float lane (rare; backends may reject).
    F64,
    /// Signed 8-bit integer lane.
    I8,
    /// Unsigned 8-bit integer lane.
    U8,
    /// Signed 16-bit integer lane.
    I16,
    /// Unsigned 16-bit integer lane.
    U16,
    /// Signed 32-bit integer lane.
    I32,
    /// Unsigned 32-bit integer lane.
    U32,
    /// Signed 64-bit integer lane.
    I64,
    /// Unsigned 64-bit integer lane.
    U64,
}

/// Storage class for a pointer.
///
/// Determines which flat block the pointer indexes into. All
/// resolved to byte offsets by the frontend (constraint B5);
/// no runtime pointer arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageClass {
    /// Per-vertex input attributes (vertex stage).
    Input,
    /// Inter-stage varyings (vertex out → fragment in).
    Output,
    /// Uniform descriptor block.
    Uniform,
    /// Read-only descriptor binding for "opaque" handles
    /// (images, samplers, sampled-images). SPIR-V's
    /// `UniformConstant` — these don't carry block data;
    /// the pointer is a descriptor reference resolved by
    /// the runtime, not a loadable memory address.
    UniformConstant,
    /// Storage descriptor block (read-write).
    StorageBuffer,
    /// Push-constant block (capped at 128 bytes).
    PushConstant,
    /// Function-local scratch.
    Function,
    /// Shader-private (per-invocation persistent).
    Private,
    /// Compute-shader workgroup-shared.
    Workgroup,
    /// Pointer into a storage-image texel, produced by
    /// `OpImageTexelPointer`. The pointee is one image
    /// texel; the only legal consumers are atomic ops.
    Image,
    /// Outgoing ray payload (`RayPayloadKHR`).
    RayPayload,
    /// Incoming ray payload (`IncomingRayPayloadKHR`).
    IncomingRayPayload,
    /// Intersection hit attribute (`HitAttributeKHR`).
    HitAttribute,
    /// Outgoing callable shader data (`CallableDataKHR`).
    CallableData,
    /// Incoming callable shader data (`IncomingCallableDataKHR`).
    IncomingCallableData,
    /// Shader record buffer (`ShaderRecordBufferKHR`).
    ShaderRecordBuffer,
    /// Physical storage buffer 64-bit GPU pointer (`SPV_KHR_physical_storage_buffer`).
    PhysicalStorageBuffer,
}

/// Image dimensionality. Maps to SPIR-V's `Dim` operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageDimensionality {
    /// 1D texture.
    Dim1D,
    /// 1D texture array.
    Dim1DArray,
    /// 2D texture (the common case).
    Dim2D,
    /// 2D texture array.
    Dim2DArray,
    /// 2D multisample texture (`MS = 1`).
    Dim2DMS,
    /// 3D texture.
    Dim3D,
    /// Cube map.
    Cube,
    /// Cube map array.
    CubeArray,
    /// 2D rect (no mipmaps, non-normalised coords).
    Rect,
    /// Buffer texture (1D, linear layout).
    Buffer,
    /// Subpass input attachment (`Dim = SubpassData`, `MS = 0`).
    SubpassData,
    /// Multisampled subpass input attachment (`Dim = SubpassData`, `MS = 1`).
    SubpassDataMs,
}

impl ImageDimensionality {
    /// Returns `true` for subpass input attachment dimensionalities
    /// (`SubpassData` and `SubpassDataMs`).
    pub const fn is_subpass(self) -> bool {
        matches!(self, Self::SubpassData | Self::SubpassDataMs)
    }
}

// ── Values ──────────────────────────────────────────────────────

/// An SSA value: an id paired with its type.
///
/// `Value` is `Clone + Copy` (Type is small enough to copy);
/// passes pass it by value freely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value {
    /// SSA identifier; unique within the owning Function.
    pub id: ValueId,
    /// The value's type.
    pub ty: Type,
}

// ── Instructions ────────────────────────────────────────────────

/// An IR instruction.
///
/// Every instruction carries the SPIR-V byte offset that
/// produced it (constraint A2) for PC-map sidecar generation
/// and crash triage. Passes that synthesise new instructions
/// inherit the offset of the original they're replacing.
#[derive(Debug, Clone)]
pub struct Inst {
    /// The operation and its operands.
    pub op: Op,
    /// Where the result lands. `None` for void-typed ops
    /// (stores, branches, returns, etc.).
    pub result: Option<Value>,
    /// Byte offset into the source SPIR-V module that
    /// produced this instruction. Preserved through rewrites.
    pub source_spirv_offset: u32,
}

/// All IR operations.
///
/// Grouped by category in the order they're typically
/// emitted by the frontend:
///
/// 1. Constants
/// 2. Arithmetic (integer + float, scalar + vector)
/// 3. Bitwise / shift
/// 4. Comparison (producing Bool)
/// 5. Vector ops (shuffle / extract / insert / dot)
/// 6. Memory (load / store / access chain)
/// 7. Type conversions
/// 8. Selection (`OpSelect`)
/// 9. Atomic operations
/// 10. Image sampling / fetching
/// 11. Fragment derivatives
/// 12. Terminators (branch / switch / return / discard)
/// 13. Phi nodes (start of merge blocks)
///
/// The variant set covers SPIR-V's GLSL 4.50 core subset;
/// less-common ops (extended-instruction-set math functions,
/// quad operations, subgroup ops) are missing and will be
/// added by phase 9.
#[derive(Debug, Clone)]
pub enum Op {
    // ── Constants ──────────────────────────────────────────────

    /// Integer constant.
    ConstInt {
        /// The value, sign-extended to i64 for any
        /// width ≤ i64.
        value: i64,
        /// Width + signedness.
        kind: IntKind,
    },
    /// Floating-point constant.
    ConstFloat {
        /// The value (always stored as f64 for precision;
        /// emitted as f32 if the IR type is F32).
        value: f64,
        /// Width.
        kind: FloatKind,
    },
    /// Vector constant — composed from element values.
    ConstVec(Vec<Value>),
    /// Zero / null value of any type.
    ConstNull,

    // ── Integer arithmetic ─────────────────────────────────────

    /// `result = a + b` (integer; signedness from operand type).
    IAdd(Value, Value),
    /// `result = a - b`.
    ISub(Value, Value),
    /// `result = a * b`.
    IMul(Value, Value),
    /// Unsigned division.
    UDiv(Value, Value),
    /// Signed division.
    SDiv(Value, Value),
    /// Unsigned remainder.
    UMod(Value, Value),
    /// Signed remainder (sign follows divisor per SPIR-V).
    SMod(Value, Value),
    /// `result = -a`.
    INeg(Value),

    // ── Float arithmetic ───────────────────────────────────────

    /// `result = a + b` (float).
    FAdd(Value, Value),
    /// `result = a - b`.
    FSub(Value, Value),
    /// `result = a * b`.
    FMul(Value, Value),
    /// `result = a / b`.
    FDiv(Value, Value),
    /// Float remainder.
    FRem(Value, Value),
    /// Fused multiply-add: `result = a * b + c`, computed with a SINGLE
    /// rounding (IEEE fma). Produced by the FMA-fusion pass from an
    /// `FAdd(FMul(a, b), c)` whose `FMul` is single-use; backends lower it
    /// to one `FMADD`/`fma`, and the interpreter uses `f32::mul_add` so the
    /// differential oracle matches the single-rounding result.
    Fma(Value, Value, Value),
    /// `result = -a`.
    FNeg(Value),
    /// `result = matrix * vector` — SPIR-V
    /// `OpMatrixTimesVector`, column-major: each result
    /// lane `i` is `Σ matrix[j][i] * vector[j]`. The
    /// backend lowers this to 4 vec×scalar broadcasts
    /// (`matrix.column[j] * vector[j]`) followed by 3
    /// vec+vec adds — every op below it already exists
    /// + is tested. The IR carries the op so the
    /// frontend's `OpAccessChain` into a struct's mat4
    /// member resolves cleanly through `Type::Mat4`.
    MatrixTimesVector {
        /// `Mat4`-typed Value (or pointer to one, in
        /// which case the backend reads the four columns
        /// at byte_offset 0, 16, 32, 48 of the matrix's
        /// storage).
        matrix: Value,
        /// Vec4-typed Value.
        vector: Value,
    },
    /// `result = transpose(matrix)` — SPIR-V `OpTranspose`.
    Transpose(Value),

    // ── Bitwise / shift ────────────────────────────────────────

    /// Bitwise AND.
    BitAnd(Value, Value),
    /// Bitwise OR.
    BitOr(Value, Value),
    /// Bitwise XOR.
    BitXor(Value, Value),
    /// Bitwise NOT.
    BitNot(Value),
    /// Pack a vec2 of f32 into a u32 as two f16 halves
    /// (`packHalf2x16`): lane 0 → low 16 bits, lane 1 → high
    /// 16.  f16 is internal to the lowering — it never
    /// appears as an IR type.
    PackHalf2x16(Value),
    /// Unpack a u32 into a vec2 of f32, treating the low /
    /// high 16 bits as two f16 values (`unpackHalf2x16`).
    UnpackHalf2x16(Value),
    /// Count leading zeros (32-bit).  CLZ on ARM64; cls/clz
    /// on Cranelift.  Returns 32 if input is 0.
    Clz(Value),
    /// Bit-reverse a 32-bit integer.  RBIT on ARM64;
    /// bitreverse on Cranelift.
    Rbit(Value),
    /// Left shift.
    Shl(Value, Value),
    /// Logical right shift (unsigned).
    LShr(Value, Value),
    /// Arithmetic right shift (signed).
    AShr(Value, Value),

    // ── Comparison ─────────────────────────────────────────────
    //
    // Integer comparisons produce Bool (i32 0/1 per B4).
    // Float comparisons specify ordered vs unordered NaN
    // semantics matching SPIR-V's FOrd*/FUnord* split.

    /// Integer equality.
    IEq(Value, Value),
    /// Integer inequality.
    INe(Value, Value),
    /// Unsigned less-than.
    ULt(Value, Value),
    /// Unsigned less-or-equal.
    ULe(Value, Value),
    /// Unsigned greater-than.
    UGt(Value, Value),
    /// Unsigned greater-or-equal.
    UGe(Value, Value),
    /// Signed less-than.
    SLt(Value, Value),
    /// Signed less-or-equal.
    SLe(Value, Value),
    /// Signed greater-than.
    SGt(Value, Value),
    /// Signed greater-or-equal.
    SGe(Value, Value),
    /// Float ordered equality (false if either operand NaN).
    FOrdEq(Value, Value),
    /// Float ordered inequality.
    FOrdNe(Value, Value),
    /// Float ordered less-than.
    FOrdLt(Value, Value),
    /// Float ordered less-or-equal.
    FOrdLe(Value, Value),
    /// Float ordered greater-than.
    FOrdGt(Value, Value),
    /// Float ordered greater-or-equal.
    FOrdGe(Value, Value),
    /// Float unordered equality (true if either operand NaN).
    FUnordEq(Value, Value),
    /// Float unordered inequality.
    FUnordNe(Value, Value),
    /// Float unordered less-than.
    FUnordLt(Value, Value),
    /// Float unordered less-or-equal.
    FUnordLe(Value, Value),
    /// Float unordered greater-than.
    FUnordGt(Value, Value),
    /// Float unordered greater-or-equal.
    FUnordGe(Value, Value),

    // ── Vector ops ─────────────────────────────────────────────

    /// `OpVectorShuffle`: produce a new vector from
    /// components of two source vectors. `components[i]`
    /// indexes into `src1 ++ src2` (so for two 4-lane
    /// sources, valid indices are 0..8).
    VectorShuffle {
        /// First source vector.
        src1: Value,
        /// Second source vector.
        src2: Value,
        /// Per-lane source indices.
        components: Vec<u32>,
    },
    /// Extract a scalar from a vector lane.
    VectorExtract {
        /// The vector.
        vector: Value,
        /// Lane index.
        index: u32,
    },
    /// Replace one lane of a vector with a scalar.
    VectorInsert {
        /// The original vector.
        vector: Value,
        /// The scalar to insert.
        scalar: Value,
        /// Lane index to replace.
        index: u32,
    },
    /// Dot product of two vectors (sum of per-lane products).
    Dot(Value, Value),
    /// Integer dot product (`OpSDot`, `OpUDot`, `OpSUDot`, and `*AccSat`).
    IntDot {
        /// Signedness of inputs (and saturation mode when `acc` is `Some`).
        kind: IntDotKind,
        /// First input (vector of ints, or packed 4x8-bit i32/u32 when `packed`).
        a: Value,
        /// Second input (vector of ints, or packed 4x8-bit i32/u32 when `packed`).
        b: Value,
        /// Optional accumulator for saturating `*AccSat` forms.
        acc: Option<Value>,
        /// True when inputs are packed 4x8-bit integers in 32-bit scalars.
        packed: bool,
    },

    // ── Memory ─────────────────────────────────────────────────

    /// Load a value through a pointer.
    Load(Value),
    /// Load the value of a stage built-in (e.g.
    /// `gl_LocalInvocationID`).  The frontend recognises an
    /// OpLoad whose source variable has a `BuiltIn`
    /// decoration and emits this op instead of `Op::Load`;
    /// the backend produces the value from the appropriate
    /// stage-ABI parameters rather than from memory.
    LoadBuiltin(BuiltinKind),
    /// Store a value through a pointer.
    Store {
        /// Pointer to store into.
        ptr: Value,
        /// Value to store.
        value: Value,
    },
    /// SPIR-V's `OpAccessChain`: produce a new pointer by
    /// adding a constant byte offset to `base`. Per
    /// constraint B5 the frontend resolves all index
    /// chains to a single byte offset at translate time;
    /// the backend never walks indices at runtime.
    ///
    /// The result Value's type is `Pointer(<base's storage
    /// class>, <pointee leaf type>)`.
    AccessChain {
        /// Base pointer.
        base: Value,
        /// Byte offset from `base` to the leaf pointee.
        byte_offset: u32,
    },
    /// SPIR-V's `OpArrayLength`: element count of the trailing
    /// `OpTypeRuntimeArray` member of a storage-buffer struct.
    ArrayLength {
        /// Pointer to the enclosing storage-buffer block struct.
        base: Value,
        /// Byte offset of the runtime-array member within the struct.
        member_offset: u32,
        /// Array element stride in bytes (`ArrayStride` or element size).
        array_stride: u32,
    },
    /// Dynamic pointer offset.  Produces `base + index *
    /// stride`, used by the frontend when an SPIR-V
    /// OpAccessChain index isn't a compile-time constant
    /// (e.g. `ssbo.data[gid.x]`).  The frontend emits this
    /// AFTER any constant-prefix `AccessChain` that walked
    /// through enclosing struct members.
    ///
    /// `base` must be a Pointer-typed Value (a Variable or
    /// the result of an AccessChain); the result has the
    /// same Pointer type.  `index` is a u32/i32 Value;
    /// `stride` is the element size in bytes (typically 4
    /// for `u32`/`f32`, 16 for `vec4<f32>`).
    PtrOffsetDynamic {
        /// Base pointer (post any constant AccessChain).
        base: Value,
        /// Dynamic 32-bit integer index.
        index: Value,
        /// Element size in bytes.  Backends pick between
        /// shift-by-log2 (power-of-two stride) and madd
        /// (general case).
        stride: u32,
    },
    /// Function-local scratch allocation (a function-scope
    /// `OpVariable`, StorageClass Function): `offset` bytes into
    /// the function's scratch area (frontend-assigned, 16-aligned),
    /// `bytes` long. The result is a Function-storage pointer;
    /// backends place the scratch area in the machine stack frame
    /// and resolve this to (frame base, offset) — no code emitted.
    /// Dynamic indices into these allocations are CLAMPED by the
    /// frontend (sandbox bounds safety is uniform across backends).
    LocalAlloc {
        /// Byte offset inside the function scratch area.
        offset: u32,
        /// Allocation size in bytes.
        bytes: u32,
    },

    // ── Type conversions ───────────────────────────────────────

    /// `floor(x)` (GLSL.std.450 Floor) — round toward -inf.
    FFloor(Value),
    /// `ceil(x)`  (GLSL.std.450 Ceil)  — round toward +inf.
    FCeil(Value),
    /// `trunc(x)` (GLSL.std.450 Trunc) — round toward zero.
    FTrunc(Value),
    /// `abs(x)` for f32 scalars and vectors (GLSL.std.450 FAbs).
    FAbs(Value),
    /// `sqrt(x)` for f32 scalars and vectors (GLSL.std.450 Sqrt).
    FSqrt(Value),
    /// `min(a, b)` for f32 scalars/vectors (GLSL.std.450 FMin).
    FMin(Value, Value),
    /// `max(a, b)` for f32 scalars/vectors (GLSL.std.450 FMax).
    FMax(Value, Value),

    /// Signed int → float.
    ConvertSToF(Value),
    /// Float → signed int (truncation toward zero per SPIR-V).
    ConvertFToS(Value),
    /// Unsigned int → float.
    ConvertUToF(Value),
    /// Float → unsigned int (truncation toward zero).
    ConvertFToU(Value),
    /// Sign-extend or truncate to a different int width
    /// keeping signedness.
    SConvert(Value, IntKind),
    /// Zero-extend or truncate keeping unsigned semantics.
    UConvert(Value, IntKind),
    /// Float-to-float width change (f32 ↔ f64).
    FConvert(Value, FloatKind),
    /// Reinterpret bits as a different type (same size).
    Bitcast(Value, Type),
    /// Convert a 64-bit unsigned integer virtual address to a physical storage buffer pointer.
    ConvertUToPtr(Value),
    /// Convert a physical storage buffer pointer to a 64-bit unsigned integer virtual address.
    ConvertPtrToU(Value),

    // ── Selection ──────────────────────────────────────────────

    /// SPIR-V's `OpSelect`: `cond ? t_val : f_val`.
    /// `cond` is Bool; `t_val` and `f_val` share a type.
    Select {
        /// Selector (Bool).
        cond: Value,
        /// Selected if cond is true.
        t_val: Value,
        /// Selected if cond is false.
        f_val: Value,
    },

    // ── Atomic ─────────────────────────────────────────────────
    //
    // All atomics MUST lower to LSE on ARM64 per constraint
    // C6 (no LDXR/STXR fallback). On x86_64 they use the
    // standard LOCK-prefixed forms.

    /// Atomic load through pointer.
    AtomicLoad(Value),
    /// Atomic store through pointer.
    AtomicStore {
        /// Pointer to store into.
        ptr: Value,
        /// Value to store.
        value: Value,
    },
    /// `*ptr += value`, returns old value.
    AtomicIAdd {
        /// Pointer.
        ptr: Value,
        /// Increment.
        value: Value,
    },
    /// Bitwise AND in place.
    AtomicAnd {
        /// Pointer.
        ptr: Value,
        /// Mask.
        value: Value,
    },
    /// Bitwise OR in place.
    AtomicOr {
        /// Pointer.
        ptr: Value,
        /// Mask.
        value: Value,
    },
    /// Bitwise XOR in place.
    AtomicXor {
        /// Pointer.
        ptr: Value,
        /// Mask.
        value: Value,
    },
    /// Atomic compare-and-swap. Returns previous value.
    AtomicCompareExchange {
        /// Pointer.
        ptr: Value,
        /// Value to compare against.
        expected: Value,
        /// Value to write if comparison succeeds.
        desired: Value,
    },
    /// `*ptr = min(*ptr, value)` (signed); returns old value.
    AtomicSMin {
        /// Pointer.
        ptr: Value,
        /// Comparand.
        value: Value,
    },
    /// `*ptr = max(*ptr, value)` (signed); returns old value.
    AtomicSMax {
        /// Pointer.
        ptr: Value,
        /// Comparand.
        value: Value,
    },
    /// `*ptr = min(*ptr, value)` (unsigned); returns old value.
    AtomicUMin {
        /// Pointer.
        ptr: Value,
        /// Comparand.
        value: Value,
    },
    /// `*ptr = max(*ptr, value)` (unsigned); returns old value.
    AtomicUMax {
        /// Pointer.
        ptr: Value,
        /// Comparand.
        value: Value,
    },
    /// Atomic unconditional swap. Returns previous value.
    AtomicExchange {
        /// Pointer.
        ptr: Value,
        /// New value.
        value: Value,
    },
    /// `*ptr += value` (32-bit float); returns old value.
    AtomicFAdd {
        /// Pointer.
        ptr: Value,
        /// Addend.
        value: Value,
    },
    /// `*ptr = min(*ptr, value)` (32-bit float minNum); returns old value.
    AtomicFMin {
        /// Pointer.
        ptr: Value,
        /// Comparand.
        value: Value,
    },
    /// `*ptr = max(*ptr, value)` (32-bit float maxNum); returns old value.
    AtomicFMax {
        /// Pointer.
        ptr: Value,
        /// Comparand.
        value: Value,
    },

    // ── Image / sampler ────────────────────────────────────────
    //
    // These lower to calls into atrium-spv-runtime. The
    // backend emits the call sequence; the runtime kernel
    // does the actual filtered sample.

    /// A descriptor-bound handle to an image / sampler /
    /// sampled-image. Produced by the frontend in place of
    /// `Op::Load` when the load targets a `UniformConstant`
    /// variable of image/sampler type — *not* a memory
    /// load, but the binding's `(set, binding)` resolved
    /// at translate time. Consumed by `CombineSampledImage`
    /// and `ImageSample*` / `ImageFetch`.
    ImageHandle {
        /// SPIR-V `DescriptorSet` decoration value.
        set:     u32,
        /// SPIR-V `Binding` decoration value.
        binding: u32,
    },
    /// A descriptor-array handle produced by `OpLoad` on an `OpAccessChain`
    /// into a descriptor array (`OpTypeArray` / `OpTypeRuntimeArray`) of
    /// images, samplers, or combined sampled images.
    ImageHandleIndexed {
        /// SPIR-V `DescriptorSet` decoration value.
        set: u32,
        /// SPIR-V `Binding` decoration value.
        binding: u32,
        /// Dynamic or constant element index (`i32` / `u32`).
        array_index: Value,
        /// True if the index, access chain, or loaded handle carries `NonUniform`.
        non_uniform: bool,
    },
    /// Load from an indexed buffer descriptor array.
    LoadIndexed {
        /// SPIR-V `DescriptorSet` decoration value.
        set: u32,
        /// SPIR-V `Binding` decoration value.
        binding: u32,
        /// Element index into the buffer array (`i32` / `u32`).
        array_index: Value,
        /// True if the index, access chain, or loaded value carries `NonUniform`.
        non_uniform: bool,
        /// Byte offset within the selected buffer (`i32` / `u32`).
        offset: Value,
    },
    /// Store to an indexed buffer descriptor array.
    StoreIndexed {
        /// SPIR-V `DescriptorSet` decoration value.
        set: u32,
        /// SPIR-V `Binding` decoration value.
        binding: u32,
        /// Element index into the buffer array (`i32` / `u32`).
        array_index: Value,
        /// True if the index or access chain carries `NonUniform`.
        non_uniform: bool,
        /// Byte offset within the selected buffer (`i32` / `u32`).
        offset: Value,
        /// Value to store.
        value: Value,
    },
    /// Atomic RMW on a 32-bit word inside an indexed buffer descriptor array.
    AtomicIndexed {
        /// Atomic operation.
        op: IndexedAtomicOp,
        /// SPIR-V `DescriptorSet` decoration value.
        set: u32,
        /// SPIR-V `Binding` decoration value.
        binding: u32,
        /// Element index into the buffer array (`i32` / `u32`).
        array_index: Value,
        /// True if the index or access chain carries `NonUniform`.
        non_uniform: bool,
        /// Byte offset within the selected buffer (`i32` / `u32`).
        offset: Value,
        /// Operand value (`i32` / `u32`).
        value: Value,
    },
    /// Atomic compare-exchange on a 32-bit word inside an indexed buffer descriptor array.
    AtomicCompareExchangeIndexed {
        /// SPIR-V `DescriptorSet` decoration value.
        set: u32,
        /// SPIR-V `Binding` decoration value.
        binding: u32,
        /// Element index into the buffer array (`i32` / `u32`).
        array_index: Value,
        /// True if the index or access chain carries `NonUniform`.
        non_uniform: bool,
        /// Byte offset within the selected buffer (`i32` / `u32`).
        offset: Value,
        /// Value to compare against (`i32` / `u32`).
        expected: Value,
        /// Value to write if comparison succeeds (`i32` / `u32`).
        desired: Value,
    },
    /// Combine an image binding and a sampler binding into
    /// a sampled-image value (SPIR-V `OpSampledImage`).
    /// Both operands are descriptor references — produced
    /// by `Op::Load` through an image/sampler variable —
    /// and the result is a `Type::SampledImage(dim)` that
    /// feeds `ImageSample*`. No native instructions are
    /// emitted: a backend just tracks the pair so it can
    /// resolve both descriptors at the sample call site.
    CombineSampledImage {
        /// Image binding (descriptor reference).
        image: Value,
        /// Sampler binding (descriptor reference).
        sampler: Value,
    },
    /// Sample an image with implicit LOD computation from
    /// fragment derivatives (fragment shader only).
    ImageSampleImplicitLod {
        /// Combined image+sampler.
        sampled_image: Value,
        /// UV (or UVW for 3D).
        coord: Value,
    },
    /// Sample an image with implicit LOD and an explicit LOD bias.
    ImageSampleBias {
        /// Combined image+sampler.
        sampled_image: Value,
        /// UV (or UVW / UV+layer).
        coord: Value,
        /// Mipmap bias.
        bias: Value,
    },
    /// Sample an image with explicit LOD.
    ImageSampleExplicitLod {
        /// Combined image+sampler.
        sampled_image: Value,
        /// UV.
        coord: Value,
        /// Mip level.
        lod: Value,
    },
    /// Screen-space derivative (`OpDPdx`/`OpDPdy`/`OpFwidth`
    /// + Fine/Coarse variants).  Computed via 2x2-quad
    /// re-execution in the rasterizer: a runtime helper
    /// records `value` per quad lane in a probe pass and
    /// returns the lane-difference in the final pass.
    /// `site` is a per-op unique id (the result ValueId)
    /// keying the quad's per-site operand store; `axis` is
    /// 0 = dFdx, 1 = dFdy, 2 = fwidth.  Result is f32 (vec
    /// derivatives are lowered component-wise by the
    /// frontend).
    Derivative {
        /// The value whose screen-space derivative is taken.
        value: Value,
        /// Per-op site id (keys the quad operand store).
        site: u32,
        /// 0 = dFdx, 1 = dFdy, 2 = fwidth.
        axis: u8,
    },
    /// Depth-comparison ("shadow") sample
    /// (`OpImageSampleDref*`).  Samples the depth texture
    /// bound at `sampled_image`, compares the sampled
    /// value against `dref` using the SAMPLER's runtime
    /// `compareOp`, and returns the (PCF-filtered) pass
    /// fraction in [0, 1] as an f32.  The compare op +
    /// filtering live in the runtime helper because they're
    /// sampler state the shader compiler can't see.
    ImageSampleDref {
        /// Combined depth-image + comparison sampler.
        sampled_image: Value,
        /// UV.
        coord: Value,
        /// Depth reference to compare against.
        dref: Value,
    },
    /// Sample a depth-comparison image with an explicit LOD.
    ImageSampleDrefExplicitLod {
        /// Combined depth-image + comparison sampler.
        sampled_image: Value,
        /// UV (or UV+layer).
        coord: Value,
        /// Depth reference to compare against.
        dref: Value,
        /// Explicit mip level.
        lod: Value,
    },
    /// Direct unfiltered texel fetch by integer coords.
    ImageFetch {
        /// Image (without sampler).
        image: Value,
        /// Integer coords.
        coord: Value,
        /// Mip level (or 0).
        lod: Option<Value>,
        /// Sample index for multisample (`MS = 1`) textures.
        sample: Option<Value>,
    },
    /// Read a texel from a storage image (`OpImageRead`).
    /// Unfiltered, no sampler — the texel address is pure
    /// integer arithmetic.  Result is always a vec4 (the
    /// shader may extract a narrower vector).
    ImageRead {
        /// Storage-image descriptor handle.
        image: Value,
        /// Integer coords (ivec2 / uvec2 for a 2D image).
        coord: Value,
    },
    /// Write a texel to a storage image (`OpImageWrite`).
    /// No result.  `texel` is a vec4; narrower image
    /// formats drop the unused lanes in the runtime helper.
    ImageWrite {
        /// Storage-image descriptor handle.
        image: Value,
        /// Integer coords.
        coord: Value,
        /// vec4 texel value to store.
        texel: Value,
    },
    /// Query the dimensions of a sampled image at a given
    /// mip level (`OpImageQuerySizeLod`).  Result is a uvec2
    /// for 2D images (width, height).  Distinct from
    /// [`Self::ImageQuerySize`] which queries storage images
    /// via the X19-anchored ImageDesc table; this op reads
    /// off the X1-anchored TexDesc table.  In v1 the LOD
    /// operand is captured but ignored at codegen (we read
    /// the base TexDesc's width/height); real multi-mip
    /// query would indirect through `mip_descs[lod]`.
    SampledImageQuerySizeLod {
        /// SampledImage (or Image) value to query.
        image: Value,
        /// Mip level (i32).  Captured but ignored in v1.
        lod:   Value,
    },
    /// Gather a 2×2 footprint of one channel
    /// (`OpImageGather`).  Returns a `vec4` whose elements
    /// are the chosen channel from each of the four texels
    /// around the sample coordinate (per GLSL ordering:
    /// (0,1), (1,1), (1,0), (0,0)).  `component` is the
    /// channel index 0..3 (RGBA).
    ImageGather {
        /// SampledImage value.
        sampled_image: Value,
        /// Sample coordinate (vec2 for 2D).
        coord: Value,
        /// i32 channel selector (0=R, 1=G, 2=B, 3=A).
        component: Value,
    },
    /// Read a texel from a specific mip level of a storage
    /// image (`OpImageRead` with `Image-Operands::Lod`).
    /// Same shape as [`Self::ImageRead`] but with an extra
    /// `lod: Value` scalar selecting the mip level.  Lowers
    /// to the runtime's `atrium_img_read_2d_lod` /
    /// `atrium_img_read_3d_lod` helpers (selected by coord
    /// lane count) on both backends.
    ImageReadLod {
        /// Storage-image handle (`Op::ImageHandle`).
        image: Value,
        /// Integer-coord vector (ivec2 for 2D, ivec3 for 3D).
        coord: Value,
        /// i32 mip level (0 = base).
        lod:   Value,
    },
    /// Write a texel to a specific mip level of a storage
    /// image (`OpImageWrite` with `Image-Operands::Lod`).
    /// Same shape as [`Self::ImageWrite`] plus a `lod`
    /// scalar; lowers to the `_lod` helpers.
    ImageWriteLod {
        /// Storage-image handle (`Op::ImageHandle`).
        image: Value,
        /// Integer-coord vector (ivec2 for 2D, ivec3 for 3D).
        coord: Value,
        /// vec4 texel value to write.
        texel: Value,
        /// i32 mip level (0 = base).
        lod:   Value,
    },
    /// Compute a pointer to a single texel of a storage
    /// image (`OpImageTexelPointer`).  The result is a
    /// pointer Value that `Atomic*` ops then operate on --
    /// this is how `imageAtomicAdd` / `imageAtomicExchange`
    /// etc. are expressed.  The texel is treated as a 32-bit
    /// integer cell (the only width SPIR-V allows for image
    /// atomics).
    ImageTexelPointer {
        /// Storage-image descriptor handle.
        image: Value,
        /// Integer coords (ivec2 / uvec2 for a 2D image).
        coord: Value,
    },
    /// Query the dimensions of a storage image
    /// (`OpImageQuerySize`).  Result is a uvec2 / uvec3
    /// holding `(width, height [, depth])`, read directly
    /// from the `ImageDesc`.  No helper call.
    ImageQuerySize(Value),
    /// Query the number of accessible mipmap levels of a
    /// sampled or storage image (`OpImageQueryLevels`).
    ImageQueryLevels(Value),

    // ── Fragment derivatives ───────────────────────────────────
    //
    // Computed by the rasterizer across 2×2 pixel quads;
    // the backend emits a call to the runtime that reads
    // from neighbouring quad pixels' varyings.

    /// Partial derivative w.r.t. screen X.
    DPdx(Value),
    /// Partial derivative w.r.t. screen Y.
    DPdy(Value),
    /// `abs(dPdx) + abs(dPdy)` — common LOD heuristic.
    Fwidth(Value),

    // ── Terminators ────────────────────────────────────────────
    //
    // Always the last instruction in their block. The IR
    // validator (phase 2) enforces this.

    /// Unconditional branch.
    Branch(BlockId),
    /// Conditional branch.
    BranchCond {
        /// Selector (Bool).
        cond: Value,
        /// Taken if cond is true.
        t_block: BlockId,
        /// Taken if cond is false.
        f_block: BlockId,
    },
    /// Multi-way branch.
    Switch {
        /// Selector (integer).
        selector: Value,
        /// (case-value, target) pairs.
        cases: Vec<(i64, BlockId)>,
        /// Fallback for unmatched values.
        default: BlockId,
    },
    /// Return from a void function.
    Return,
    /// Return a value.
    ReturnValue(Value),
    /// Discard the current fragment (fragment shader only).
    Discard,

    // ── Phi ────────────────────────────────────────────────────

    /// SSA phi node. Always at the start of a merge block;
    /// the IR validator (phase 2) enforces that.
    Phi(Vec<PhiArm>),

    // ── Synchronisation ────────────────────────────────────────

    /// Workgroup-scope control barrier (SPIR-V's
    /// `OpControlBarrier` with `Scope::Workgroup` execution
    /// scope, and any memory scope / semantics).  Every
    /// invocation in the workgroup must reach this point before
    /// any moves past it.
    ///
    /// Memory scope and semantics from the SPIR-V operands are
    /// intentionally not carried in the IR: Atrium's tier-2
    /// dispatcher implements all four meaningful combinations
    /// (Workgroup / Subgroup × Acquire / Release / AcqRel) as
    /// a single synchronous wait at this point, because the
    /// only synchronisation primitive the dispatcher has is
    /// the per-workgroup `std::sync::Barrier`.  Atomic ops
    /// within the workgroup carry their own ordering via
    /// `Op::AtomicIAdd` etc.
    ///
    /// `OpControlBarrier` with non-Workgroup execution scope
    /// (e.g. Device or Subgroup) is rejected at frontend
    /// translation time: tier-2 has no Device-scope parallel
    /// dispatcher, and at subgroupSize=1 a Subgroup-scope
    /// barrier is trivially satisfied by every invocation.
    /// The frontend short-circuits Subgroup-scope to
    /// translate-as-nothing.
    ///
    /// `OpMemoryBarrier` (no execution scope, just memory
    /// fences) is currently translated as a no-op: the only
    /// memory the dispatcher actually parallelises across is
    /// workgroup-shared memory, which Op::Barrier already
    /// covers.  Add a separate Op::MemoryBarrier in the
    /// future if we add device-shared memory paths that need
    /// cache fences without a barrier.
    /// Workgroup-only execution + memory barrier (`OpControlBarrier`).
    Barrier,
    /// Memory-only barrier (`OpMemoryBarrier` or `OpLoad`/`OpStore`
    /// Vulkan memory-model availability/visibility semantics) without
    /// execution synchronization.
    MemoryBarrier,
    /// Read the 64-bit shader/device clock counter (`OpReadClockKHR`).
    ReadClock {
        /// `true` for device scope, `false` for subgroup scope.
        device_scope: bool,
    },

    // ── Subgroup ───────────────────────────────────────────────

    /// A subgroup operation with real (multi-lane) semantics.
    /// Only emitted when the frontend runs with
    /// `native_subgroups` (GPU backends); the default lowering
    /// collapses `OpGroupNonUniform*` to subgroupSize = 1 and
    /// never produces this op, so the CPU backends never see it.
    /// `args` are the SPIR-V operands after the execution scope
    /// (and group operation), in SPIR-V order.
    Subgroup {
        /// Which operation.
        op: SubgroupOp,
        /// Operands.
        args: Vec<Value>,
    },

    // ── Fragment helper demote ─────────────────────────────────

    /// Demote the current fragment to a helper invocation
    /// (`OpDemoteToHelperInvocation`), continuing execution so
    /// quad derivatives keep working while suppressing stores/exports.
    Demote,

    // ── Ray Query & Ray Tracing (KHR) ──────────────────────────

    /// Descriptor-bound acceleration structure handle
    /// (`OpTypeAccelerationStructureKHR`).
    AccelStructHandle {
        /// SPIR-V `DescriptorSet` decoration value.
        set: u32,
        /// SPIR-V `Binding` decoration value.
        binding: u32,
    },
    /// Indexed acceleration structure handle from a descriptor array
    /// (`OpAccessChain` into `OpTypeArray`/`OpTypeRuntimeArray` of `OpTypeAccelerationStructureKHR`).
    AccelStructHandleIndexed {
        /// SPIR-V `DescriptorSet` decoration value.
        set: u32,
        /// SPIR-V `Binding` decoration value.
        binding: u32,
        /// Dynamic or constant descriptor array element index (`i32` / `u32`).
        array_index: Value,
        /// True when indexed with `Decoration::NonUniform`.
        non_uniform: bool,
    },
    /// Convert a 64-bit integer or `uvec2` device address to an acceleration
    /// structure handle (`OpConvertUToAccelerationStructureKHR`).
    ConvertUToAccelStruct(Value),
    /// `OpRayQueryInitializeKHR`.
    RayQueryInitialize {
        /// Ray query variable pointer.
        ray_query: Value,
        /// Acceleration structure handle.
        accel_struct: Value,
        /// Ray flags (`u32`).
        ray_flags: Value,
        /// Cull mask (`u32`, 8-bit).
        cull_mask: Value,
        /// World-space ray origin (`vec3<f32>`).
        origin: Value,
        /// Ray minimum extent (`f32`).
        t_min: Value,
        /// World-space ray direction (`vec3<f32>`).
        direction: Value,
        /// Ray maximum extent (`f32`).
        t_max: Value,
    },
    /// `OpRayQueryProceedKHR` -> `bool`.
    RayQueryProceed(Value),
    /// `OpRayQueryTerminateKHR`.
    RayQueryTerminate(Value),
    /// `OpRayQueryGenerateIntersectionKHR`.
    RayQueryGenerateIntersection {
        /// Ray query variable pointer.
        ray_query: Value,
        /// Candidate hit distance (`f32`).
        hit_t: Value,
    },
    /// `OpRayQueryConfirmIntersectionKHR`.
    RayQueryConfirmIntersection(Value),
    /// `OpRayQueryGet*KHR` query accessor.
    RayQueryGet {
        /// Ray query variable pointer.
        ray_query: Value,
        /// Which field to read.
        query: RayQueryKind,
        /// `Some(bool)` (`committed`) for `GetIntersection*KHR`, `None` for ray state.
        committed: Option<Value>,
    },
    /// `OpTraceRayKHR`.
    TraceRay {
        /// Acceleration structure handle.
        accel_struct: Value,
        /// Ray flags (`u32`).
        ray_flags: Value,
        /// Cull mask (`u32`, 8-bit).
        cull_mask: Value,
        /// SBT hit-group record offset (`u32`).
        sbt_offset: Value,
        /// SBT hit-group record stride (`u32`).
        sbt_stride: Value,
        /// Miss shader index (`u32`).
        miss_index: Value,
        /// World-space ray origin (`vec3<f32>`).
        origin: Value,
        /// Ray minimum extent (`f32`).
        t_min: Value,
        /// World-space ray direction (`vec3<f32>`).
        direction: Value,
        /// Ray maximum extent (`f32`).
        t_max: Value,
        /// Ray payload variable pointer.
        payload: Value,
    },
    /// `OpReportIntersectionKHR` -> `bool`.
    ReportIntersection {
        /// Hit distance (`f32`).
        hit_t: Value,
        /// Hit kind (`u32`).
        hit_kind: Value,
    },
    /// `OpIgnoreIntersectionKHR`.
    IgnoreIntersection,
    /// `OpTerminateRayKHR`.
    TerminateRay,
    /// `OpExecuteCallableKHR`.
    ExecuteCallable {
        /// SBT callable index (`u32`).
        sbt_index: Value,
        /// Callable data variable pointer.
        callable_data: Value,
    },
}

/// Atomic operation for [`Op::AtomicIndexed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedAtomicOp {
    /// `*ptr += value`, returns old value.
    IAdd,
    /// Bitwise AND in place.
    And,
    /// Bitwise OR in place.
    Or,
    /// Bitwise XOR in place.
    Xor,
    /// Signed minimum.
    SMin,
    /// Signed maximum.
    SMax,
    /// Unsigned minimum.
    UMin,
    /// Unsigned maximum.
    UMax,
    /// Unconditional swap.
    Exchange,
    /// 32-bit float add.
    FAdd,
    /// 32-bit float minNum.
    FMin,
    /// 32-bit float maxNum.
    FMax,
}

/// Kind of descriptor array binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DescriptorArrayKind {
    /// Storage or uniform buffer array.
    Buffer,
    /// Storage image array (`OpTypeImage` with Sampled=2).
    StorageImage,
    /// Combined image+sampler array (`OpTypeSampledImage`).
    CombinedImageSampler,
    /// Sampled image array (`OpTypeImage` with Sampled=1).
    SampledImage,
    /// Sampler array (`OpTypeSampler`).
    Sampler,
    /// Acceleration structure array (`OpTypeAccelerationStructureKHR`).
    AccelerationStructure,
}

/// A declared descriptor array binding on a [`Function`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DescriptorArrayBinding {
    /// Descriptor set.
    pub set: u32,
    /// Binding within the set.
    pub binding: u32,
    /// Descriptor kind.
    pub kind: DescriptorArrayKind,
    /// Compile-time element count for `OpTypeArray`, or `None` for
    /// unbounded `OpTypeRuntimeArray`.
    pub array_len: Option<u32>,
}

/// Which field an `OpRayQueryGet*KHR` instruction queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RayQueryKind {
    /// `OpRayQueryGetIntersectionTypeKHR`.
    IntersectionType,
    /// `OpRayQueryGetIntersectionTKHR`.
    T,
    /// `OpRayQueryGetIntersectionInstanceCustomIndexKHR`.
    InstanceCustomIndex,
    /// `OpRayQueryGetIntersectionInstanceIdKHR`.
    InstanceId,
    /// `OpRayQueryGetIntersectionInstanceShaderBindingTableRecordOffsetKHR`.
    InstanceSbtOffset,
    /// `OpRayQueryGetIntersectionGeometryIndexKHR`.
    GeometryIndex,
    /// `OpRayQueryGetIntersectionPrimitiveIndexKHR`.
    PrimitiveIndex,
    /// `OpRayQueryGetIntersectionBarycentricsKHR`.
    Barycentrics,
    /// `OpRayQueryGetIntersectionFrontFaceKHR`.
    FrontFace,
    /// `OpRayQueryGetIntersectionCandidateAABBOpaqueKHR`.
    CandidateAabbOpaque,
    /// `OpRayQueryGetWorldRayOriginKHR`.
    WorldRayOrigin,
    /// `OpRayQueryGetWorldRayDirectionKHR`.
    WorldRayDirection,
    /// `OpRayQueryGetRayTMinKHR`.
    RayTMin,
    /// `OpRayQueryGetRayFlagsKHR`.
    RayFlags,
    /// `OpRayQueryGetIntersectionObjectRayOriginKHR`.
    ObjectRayOrigin,
    /// `OpRayQueryGetIntersectionObjectRayDirectionKHR`.
    ObjectRayDirection,
    /// `OpRayQueryGetIntersectionObjectToWorldKHR` (`mat4x3`).
    ObjectToWorld,
    /// `OpRayQueryGetIntersectionWorldToObjectKHR` (`mat4x3`).
    WorldToObject,
}

/// Arithmetic of a subgroup reduction or scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupArith {
    /// Integer add.
    IAdd,
    /// Float add.
    FAdd,
    /// Integer multiply.
    IMul,
    /// Float multiply.
    FMul,
    /// Signed minimum.
    SMin,
    /// Unsigned minimum.
    UMin,
    /// Float minimum.
    FMin,
    /// Signed maximum.
    SMax,
    /// Unsigned maximum.
    UMax,
    /// Float maximum.
    FMax,
    /// Bitwise (or, on bool, logical) and.
    And,
    /// Bitwise (or, on bool, logical) or.
    Or,
    /// Bitwise (or, on bool, logical) xor.
    Xor,
}

/// Subgroup operations (`OpGroupNonUniform*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubgroupOp {
    /// True in the lowest active invocation.
    Elect,
    /// `args[0]` (bool) true in every active invocation.
    All,
    /// `args[0]` (bool) true in some active invocation.
    Any,
    /// `args[0]` equal in every active invocation.
    AllEqual,
    /// uvec4 bit mask of active invocations where `args[0]` is true.
    Ballot,
    /// `args[0]` from invocation `args[1]` (dynamically uniform).
    Broadcast,
    /// `args[0]` from the lowest active invocation.
    BroadcastFirst,
    /// `args[0]` from invocation `args[1]`.
    Shuffle,
    /// `args[0]` from invocation `id ^ args[1]`.
    ShuffleXor,
    /// `args[0]` from invocation `id - args[1]`.
    ShuffleUp,
    /// `args[0]` from invocation `id + args[1]`.
    ShuffleDown,
    /// `args[0]` rotated within the wave or optional cluster `args[2]` by `args[1]`.
    Rotate,
    /// Reduction over the active invocations.
    Reduce(GroupArith),
    /// Inclusive prefix over the active invocations, in id order.
    InclusiveScan(GroupArith),
    /// Exclusive prefix (identity in the lowest active invocation).
    ExclusiveScan(GroupArith),
}

impl Op {
    /// Returns `true` if this op is a basic-block terminator.
    pub const fn is_terminator(&self) -> bool {
        matches!(
            self,
            Op::Branch(_)
                | Op::BranchCond { .. }
                | Op::Switch { .. }
                | Op::Return
                | Op::ReturnValue(_)
                | Op::Discard
        )
    }

    /// Append every SSA `ValueId` this op **reads** (its operands) to `out`.
    ///
    /// Exhaustive — there is no wildcard arm, so adding an `Op` variant
    /// forces this to be updated. Correctness of use-count-based passes (the
    /// FMA-fusion single-use check) depends on this never undercounting: a
    /// missed operand there would let the pass delete a value still in use.
    pub fn referenced_value_ids(&self, out: &mut Vec<ValueId>) {
        use Op::*;
        match self {
            ConstInt { .. } | ConstFloat { .. } | ConstNull
            | LoadBuiltin(_) | ImageHandle { .. } | AccelStructHandle { .. }
            | LocalAlloc { .. } | Branch(_) | Return | Discard | Demote
            | IgnoreIntersection | TerminateRay | Barrier | MemoryBarrier | ReadClock { .. } => {}

            Subgroup { args, .. } => out.extend(args.iter().map(|a| a.id)),

            RayQueryInitialize { ray_query, accel_struct, ray_flags, cull_mask, origin, t_min, direction, t_max } => {
                out.extend([ray_query.id, accel_struct.id, ray_flags.id, cull_mask.id, origin.id, t_min.id, direction.id, t_max.id]);
            }
            RayQueryProceed(rq) | RayQueryTerminate(rq) | RayQueryConfirmIntersection(rq) => out.push(rq.id),
            RayQueryGenerateIntersection { ray_query, hit_t } => {
                out.push(ray_query.id);
                out.push(hit_t.id);
            }
            RayQueryGet { ray_query, committed, .. } => {
                out.push(ray_query.id);
                if let Some(c) = committed { out.push(c.id); }
            }
            TraceRay { accel_struct, ray_flags, cull_mask, sbt_offset, sbt_stride, miss_index, origin, t_min, direction, t_max, payload } => {
                out.extend([accel_struct.id, ray_flags.id, cull_mask.id, sbt_offset.id, sbt_stride.id, miss_index.id, origin.id, t_min.id, direction.id, t_max.id, payload.id]);
            }
            ReportIntersection { hit_t, hit_kind } => {
                out.push(hit_t.id);
                out.push(hit_kind.id);
            }
            ExecuteCallable { sbt_index, callable_data } => {
                out.push(sbt_index.id);
                out.push(callable_data.id);
            }

            INeg(a) | FNeg(a) | BitNot(a) | PackHalf2x16(a) | UnpackHalf2x16(a)
            | Clz(a) | Rbit(a) | Load(a) | FFloor(a) | FCeil(a) | FTrunc(a)
            | FAbs(a) | FSqrt(a) | ConvertSToF(a) | ConvertFToS(a)
            | ConvertUToF(a) | ConvertFToU(a) | SConvert(a, _) | UConvert(a, _)
            | FConvert(a, _) | Bitcast(a, _) | AtomicLoad(a) | ImageQuerySize(a)
            | ImageQueryLevels(a)
            | DPdx(a) | DPdy(a) | Fwidth(a) | ReturnValue(a)
            | BranchCond { cond: a, .. } | Switch { selector: a, .. }
            | AccessChain { base: a, .. } | ArrayLength { base: a, .. }
            | VectorExtract { vector: a, .. }
            | Transpose(a)
            | Derivative { value: a, .. }
            | ConvertUToAccelStruct(a)
            | ConvertUToPtr(a)
            | ConvertPtrToU(a) => out.push(a.id),

            IAdd(a, b) | ISub(a, b) | IMul(a, b) | UDiv(a, b) | SDiv(a, b)
            | UMod(a, b) | SMod(a, b) | FAdd(a, b) | FSub(a, b) | FMul(a, b)
            | FDiv(a, b) | FRem(a, b) | BitAnd(a, b) | BitOr(a, b) | BitXor(a, b)
            | Shl(a, b) | LShr(a, b) | AShr(a, b) | IEq(a, b) | INe(a, b)
            | ULt(a, b) | ULe(a, b) | UGt(a, b) | UGe(a, b) | SLt(a, b)
            | SLe(a, b) | SGt(a, b) | SGe(a, b) | FOrdEq(a, b) | FOrdNe(a, b)
            | FOrdLt(a, b) | FOrdLe(a, b) | FOrdGt(a, b) | FOrdGe(a, b)
            | FUnordEq(a, b) | FUnordNe(a, b) | FUnordLt(a, b) | FUnordLe(a, b)
            | FUnordGt(a, b) | FUnordGe(a, b) | FMin(a, b) | FMax(a, b)
            | Dot(a, b) | MatrixTimesVector { matrix: a, vector: b }
            | PtrOffsetDynamic { base: a, index: b, .. }
            | CombineSampledImage { image: a, sampler: b }
            | ImageSampleImplicitLod { sampled_image: a, coord: b }
            | ImageRead { image: a, coord: b }
            | ImageTexelPointer { image: a, coord: b }
            | SampledImageQuerySizeLod { image: a, lod: b }
            | VectorShuffle { src1: a, src2: b, .. }
            | VectorInsert { vector: a, scalar: b, .. }
            | Store { ptr: a, value: b } | AtomicStore { ptr: a, value: b }
            | AtomicIAdd { ptr: a, value: b } | AtomicAnd { ptr: a, value: b }
            | AtomicOr { ptr: a, value: b } | AtomicXor { ptr: a, value: b }
            | AtomicSMin { ptr: a, value: b } | AtomicSMax { ptr: a, value: b }
            | AtomicUMin { ptr: a, value: b } | AtomicUMax { ptr: a, value: b }
            | AtomicExchange { ptr: a, value: b }
            | AtomicFAdd { ptr: a, value: b }
            | AtomicFMin { ptr: a, value: b }
            | AtomicFMax { ptr: a, value: b } => {
                out.push(a.id);
                out.push(b.id);
            }

            Fma(a, b, c) | Select { cond: a, t_val: b, f_val: c }
            | ImageSampleBias { sampled_image: a, coord: b, bias: c }
            | ImageSampleExplicitLod { sampled_image: a, coord: b, lod: c }
            | ImageSampleDref { sampled_image: a, coord: b, dref: c }
            | ImageGather { sampled_image: a, coord: b, component: c }
            | ImageReadLod { image: a, coord: b, lod: c }
            | AtomicCompareExchange { ptr: a, expected: b, desired: c } => {
                out.push(a.id);
                out.push(b.id);
                out.push(c.id);
            }
            ImageSampleDrefExplicitLod { sampled_image: a, coord: b, dref: c, lod: d } => {
                out.push(a.id);
                out.push(b.id);
                out.push(c.id);
                out.push(d.id);
            }

            ImageFetch { image, coord, lod, sample } => {
                out.push(image.id);
                out.push(coord.id);
                if let Some(l) = lod { out.push(l.id); }
                if let Some(s) = sample { out.push(s.id); }
            }
            ImageWrite { image, coord, texel } => {
                out.push(image.id);
                out.push(coord.id);
                out.push(texel.id);
            }
            ImageWriteLod { image, coord, texel, lod } => {
                out.push(image.id);
                out.push(coord.id);
                out.push(texel.id);
                out.push(lod.id);
            }
            ImageHandleIndexed { array_index, .. }
            | AccelStructHandleIndexed { array_index, .. } => out.push(array_index.id),
            LoadIndexed { array_index, offset, .. } => {
                out.push(array_index.id);
                out.push(offset.id);
            }
            StoreIndexed { array_index, offset, value, .. }
            | AtomicIndexed { array_index, offset, value, .. } => {
                out.push(array_index.id);
                out.push(offset.id);
                out.push(value.id);
            }
            AtomicCompareExchangeIndexed { array_index, offset, expected, desired, .. } => {
                out.push(array_index.id);
                out.push(offset.id);
                out.push(expected.id);
                out.push(desired.id);
            }
            ConstVec(elems) => for e in elems { out.push(e.id); },
            Phi(arms) => for arm in arms { out.push(arm.value.id); },
            IntDot { a, b, acc, .. } => {
                out.push(a.id);
                out.push(b.id);
                if let Some(c) = acc { out.push(c.id); }
            }
        }
    }
}

/// Where a fragment stage's sampled images sit in its descriptor table on
/// the CPU tiers (see [`assign_cpu_image_slots`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSlots {
    /// Every image is in this one set (or there are none): an image at
    /// binding `b` is slot `b`, descriptor arrays included, as before sets
    /// were told apart.
    OneSet(u32),
    /// Images from more than one set, each `(set, binding)` at its own
    /// slot: their place in `(set, binding)` order.
    Remapped(Vec<ImageSlot>),
}

/// One `(set, binding)` image and the descriptor-table slot it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSlot {
    /// `DescriptorSet` decoration.
    pub set: u32,
    /// `Binding` decoration.
    pub binding: u32,
    /// Descriptor-table slot.
    pub slot: u32,
}

/// Gives a fragment stage's sampled images distinct descriptor-table slots
/// on the CPU tiers, whose backends take an image's slot from the
/// `binding` of its [`Op::ImageHandle`]. With images in one set nothing
/// changes. With images in several sets each `ImageHandle` is rewritten to
/// set 0 and its slot (the place of its `(set, binding)` in sorted order),
/// and the host fills each slot from the `(set, binding)` it names. A
/// descriptor array with images in more than one set has no such layout
/// and is refused, and so is a module with images in several sets that
/// holds another stage's entry point beside the fragment one. Modules with
/// no fragment entry point are left alone (`OneSet(0)`).
pub fn assign_cpu_image_slots(module: &mut Module) -> Result<ImageSlots, String> {
    if !module.entry_points.iter().any(|e| e.stage == ShaderStage::Fragment) {
        return Ok(ImageSlots::OneSet(0));
    }
    let mut keys: Vec<(u32, u32)> = Vec::new();
    let mut indexed = false;
    for f in &module.functions {
        for i in f.blocks.values().flat_map(|b| &b.insts) {
            match i.op {
                Op::ImageHandle { set, binding } => keys.push((set, binding)),
                Op::ImageHandleIndexed { set, binding, .. } => {
                    keys.push((set, binding));
                    indexed = true;
                }
                _ => {}
            }
        }
    }
    keys.sort_unstable();
    keys.dedup();
    let first_set = keys.first().map_or(0, |k| k.0);
    if keys.iter().all(|k| k.0 == first_set) {
        return Ok(ImageSlots::OneSet(first_set));
    }
    if indexed {
        return Err("a descriptor array of images beside images of another set".into());
    }
    // The rewrite covers every function, and the host fills only the
    // fragment table by these slots.
    if module.entry_points.iter().any(|e| e.stage != ShaderStage::Fragment) {
        return Err("images of several sets in a module with more than the fragment stage".into());
    }
    let slots: Vec<ImageSlot> = keys.iter().zip(0u32..)
        .map(|(&(set, binding), slot)| ImageSlot { set, binding, slot })
        .collect();
    for f in &mut module.functions {
        for b in f.blocks.values_mut() {
            for i in &mut b.insts {
                if let Op::ImageHandle { set, binding } = &mut i.op {
                    if let Some(s) = slots.iter().find(|s| (s.set, s.binding) == (*set, *binding)) {
                        *set = 0;
                        *binding = s.slot;
                    }
                }
            }
        }
    }
    Ok(ImageSlots::Remapped(slots))
}

/// FMA fusion: rewrite `FAdd(FMul(a, b), c)` (and the symmetric
/// `FAdd(c, FMul(a, b))`) into `Fma(a, b, c)` when the `FMul`'s scalar-`F32`
/// result is **used exactly once** (so deleting it is safe) and both ops sit
/// in the same block. Backends lower `Fma` to a single FMADD — the entire
/// measured ~1.3× gap to LLVM on compute-heavy shaders was this fusion (see
/// `bench_fs_codegen`). Vectors are left alone for now (scalar-only).
pub fn fuse_fma(module: &mut Module) {
    for func in module.functions.iter_mut() {
        // Function-wide textual use-count of every value.
        let mut uses: HashMap<ValueId, u32> = HashMap::new();
        let mut scratch = Vec::new();
        for block in func.blocks.values() {
            for inst in &block.insts {
                scratch.clear();
                inst.op.referenced_value_ids(&mut scratch);
                for id in &scratch {
                    let count = uses.entry(*id).or_insert(0);
                    *count = count.saturating_add(1);
                }
            }
        }
        for block in func.blocks.values_mut() {
            fuse_fma_block(block, &uses);
        }
    }
}

fn fuse_fma_block(block: &mut Block, uses: &HashMap<ValueId, u32>) {
    // Single-use scalar-F32 FMuls defined in this block → their (a, b).
    let mut mul_src: HashMap<ValueId, (Value, Value)> = HashMap::new();
    for inst in &block.insts {
        if let (Op::FMul(a, b), Some(res)) = (&inst.op, &inst.result) {
            if res.ty == Type::F32 && uses.get(&res.id).copied().unwrap_or(0) == 1 {
                mul_src.insert(res.id, (a.clone(), b.clone()));
            }
        }
    }
    if mul_src.is_empty() { return; }

    let mut fused: std::collections::HashSet<ValueId> = std::collections::HashSet::new();
    for inst in block.insts.iter_mut() {
        let is_f32 = inst.result.as_ref().map_or(false, |v| v.ty == Type::F32);
        if let (Op::FAdd(l, r), true) = (&inst.op, is_f32) {
            // Prefer the lhs mul; fall back to rhs. The other operand becomes
            // the fma addend. (A single-use mul appears in exactly one FAdd,
            // so no mul is fused twice; the `fused` set only guards the rare
            // a*b + a*b shape where both operands name the same mul.)
            let pick = if let Some((a, b)) = mul_src.get(&l.id).filter(|_| !fused.contains(&l.id)) {
                Some((l.id, a.clone(), b.clone(), r.clone()))
            } else if let Some((a, b)) = mul_src.get(&r.id).filter(|_| !fused.contains(&r.id)) {
                Some((r.id, a.clone(), b.clone(), l.clone()))
            } else { None };
            if let Some((mul_id, a, b, c)) = pick {
                fused.insert(mul_id);
                inst.op = Op::Fma(a, b, c);
            }
        }
    }
    if fused.is_empty() { return; }
    // Drop the now-dead FMul definitions.
    block.insts.retain(|inst| {
        !matches!(&inst.op, Op::FMul(..))
            || inst.result.as_ref().map_or(true, |v| !fused.contains(&v.id))
    });
}

/// Signedness mode for integer dot product (`SPV_KHR_integer_dot_product`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntDotKind {
    /// Both inputs interpreted as signed (`OpSDot` / `OpSDotAccSat`).
    Signed,
    /// Both inputs interpreted as unsigned (`OpUDot` / `OpUDotAccSat`).
    Unsigned,
    /// First input signed, second input unsigned (`OpSUDot` / `OpSUDotAccSat`).
    SignedUnsigned,
}

/// Width + signedness for integer constants and conversions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntKind {
    /// Signed 8-bit.
    I8,
    /// Unsigned 8-bit.
    U8,
    /// Signed 16-bit.
    I16,
    /// Unsigned 16-bit.
    U16,
    /// Signed 32-bit.
    I32,
    /// Unsigned 32-bit.
    U32,
    /// Signed 64-bit.
    I64,
    /// Unsigned 64-bit.
    U64,
}

/// Width for float constants and conversions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatKind {
    /// 16-bit.
    F16,
    /// 32-bit.
    F32,
    /// 64-bit.
    F64,
}

/// One arm of a phi node.
#[derive(Debug, Clone)]
pub struct PhiArm {
    /// Predecessor block.
    pub from: BlockId,
    /// Value as observed from that predecessor.
    pub value: Value,
}

// ── Blocks ──────────────────────────────────────────────────────

/// A basic block.
///
/// Blocks are typed by their role in the structured CFG.
/// The frontend recovers this from SPIR-V's
/// `OpSelectionMerge` / `OpLoopMerge` markers (constraint
/// A4). The backend uses block kind to emit structured
/// control flow without falling back to general CFG
/// reconstruction.
#[derive(Debug, Clone)]
pub struct Block {
    /// Block identifier.
    pub id: BlockId,
    /// Role in the structured CFG.
    pub kind: BlockKind,
    /// Instructions in source order. The last entry is
    /// always a terminator (`Branch`, `BranchCond`,
    /// `Switch`, `Return`, `ReturnValue`, or `Discard`).
    /// Phi nodes, when present, come first (before
    /// non-phi instructions). IR validator enforces.
    pub insts: Vec<Inst>,
}

/// A block's role in the structured CFG.
///
/// `Linear` is a straight-line block; the four `Header`
/// variants mark the start of a structured construct and
/// carry the merge / continue targets the backend uses to
/// emit the equivalent control flow.
#[derive(Debug, Clone)]
pub enum BlockKind {
    /// Straight-line block ending in an unconditional
    /// branch or return.
    Linear,
    /// Start of an if/else construct. The terminator is
    /// `BranchCond { t, f }`; control reconverges at
    /// `merge`.
    IfHeader {
        /// Merge block where both arms reconverge.
        merge: BlockId,
    },
    /// Start of a loop. The header always branches into
    /// the loop body; the loop exits to `merge`; the
    /// back-edge from the body lands at `continue_`.
    LoopHeader {
        /// Block reached when the loop exits.
        merge: BlockId,
        /// Block where back-edges land (the continue target).
        continue_: BlockId,
    },
    /// Start of a switch. The terminator is `Switch`;
    /// control reconverges at `merge`.
    SwitchHeader {
        /// Merge block where all cases (including default)
        /// reconverge.
        merge: BlockId,
    },
    /// A merge point where multiple predecessors join.
    /// Phi nodes (if any) sit at the top of these blocks.
    Merge,
}

// ── Functions ───────────────────────────────────────────────────

/// A single function.
///
/// Top-level functions correspond to SPIR-V function
/// definitions. The entry-point function for a stage
/// (vertex / fragment / compute) is named in the
/// containing `Module::entry_points`.
#[derive(Debug, Clone)]
pub struct Function {
    /// Function name. Entry-point functions are named per
    /// the SPIR-V's `OpEntryPoint` operand and become
    /// exported `atrium_*_main` symbols in the compiled
    /// `.so`.
    pub name: String,
    /// Which shader stage this function belongs to.
    /// Non-entry functions inherit their caller's stage;
    /// for now we don't allow cross-stage function calls
    /// (each shader is a self-contained graph).
    pub stage: ShaderStage,
    /// Function parameters (in declaration order).
    pub params: Vec<Value>,
    /// Function return type.
    pub return_type: Type,
    /// Entry block id.
    pub entry_block: BlockId,
    /// Block storage, keyed by id.
    pub blocks: HashMap<BlockId, Block>,
    /// Compute-shader workgroup size (`LocalSize` SPIR-V
    /// execution mode).  `None` for non-compute functions
    /// and for compute functions that left LocalSize at its
    /// implicit default; backends should treat `None` as
    /// `(1, 1, 1)`.  Used by Op::LoadBuiltin to compute
    /// `gl_GlobalInvocationID = WorkgroupId * LocalSize +
    /// LocalInvocationID` at codegen time.
    pub local_size: Option<(u32, u32, u32)>,
    /// Per-variable descriptor bindings: ValueId of a
    /// Variable in this function -> (set, binding) from the
    /// SPIR-V `DescriptorSet` / `Binding` decorations.
    ///
    /// Today populated for StorageBuffer variables only (the
    /// multi-binding compute arc).  Uniform/UniformConstant
    /// bindings are flattened into `Module::uniforms` with
    /// pre-resolved offsets and don't need per-variable
    /// lookup at codegen.  Image/sampler descriptors are
    /// resolved via `Op::ImageHandle { set, binding }` which
    /// carries the binding inline.
    pub ssbo_bindings: HashMap<u32, (u32, u32)>,
    /// Per-variable Uniform buffer bindings (`StorageClass::Uniform`):
    /// ValueId of a Variable in this function -> `(set, binding)`.
    pub ubo_bindings: HashMap<u32, (u32, u32)>,
    /// Descriptor array bindings declared / used by this function.
    pub descriptor_arrays: Vec<DescriptorArrayBinding>,
    /// Total byte size of the per-workgroup scratch buffer
    /// this compute function needs, computed at frontend time
    /// from the sum of its `StorageClass::Workgroup` OpVariable
    /// sizes (aligned).  Zero if the shader declares no
    /// workgroup-shared memory.  The host dispatcher
    /// allocates a buffer of this size per worker thread and
    /// passes its base pointer as the `workgroup_buf` ABI
    /// slot (10th cs_main argument, at SP+8).
    pub workgroup_size: u32,
    /// Total function-local scratch bytes (sum of `LocalAlloc`
    /// sizes, 16-aligned). Backends reserve this in the stack
    /// frame. Capped by the frontend at 4096 (sandbox).
    pub scratch_bytes: u32,
    /// Per-variable byte offsets inside the workgroup
    /// scratch buffer.  Indexed by the variable's IR
    /// ValueId; codegen resolves Workgroup-storage OpVariable
    /// to `(workgroup_buf_ptr, offset)`.
    pub workgroup_var_offset: HashMap<ValueId, u32>,
    /// Per-variable byte offsets inside the VS `out_varyings`
    /// buffer.  Indexed by the variable's IR ValueId; codegen
    /// resolves Location-decorated `Output`-storage
    /// OpVariable to `(out_varyings_ptr, offset)`.  BuiltIn
    /// outputs (e.g. `gl_Position`) are NOT in this map --
    /// they stay on the legacy `out_position` (params[6])
    /// path through the BuiltIn translation.  Empty for FS
    /// / CS shaders.
    pub output_varying_byte_offset: HashMap<ValueId, u32>,
    /// Per-variable byte offsets inside the VS
    /// `in_attributes` / FS `in_varyings` buffer.  Indexed
    /// by the variable's IR ValueId; codegen resolves
    /// Location-decorated `Input`-storage OpVariable to
    /// `(in_buffer_ptr, offset)`.  Without this map a shader
    /// with multiple Inputs would read all of them from
    /// offset 0 (the symptom: a VS reading `in_pos` at
    /// Location 0 and `in_color` at Location 1 both read
    /// from the position bytes).
    pub input_varying_byte_offset: HashMap<ValueId, u32>,
    /// IR ValueId of the `Output`-storage OpVariable decorated
    /// `BuiltIn FragDepth`, if this fragment shader writes
    /// `gl_FragDepth`.  Codegen routes stores to this variable to
    /// the FS `out_depth` pointer (params[9]) instead of the
    /// `out_color` table (params[8]); the rasterizer then runs a
    /// late depth test against the shader-written value.  `None`
    /// for VS / CS and for FS that don't write depth.
    pub frag_depth_output: Option<ValueId>,
    /// IR ValueId of the `Output`-storage OpVariable decorated
    /// `BuiltIn SampleMask`, if this fragment shader writes `gl_SampleMask`.
    pub sample_mask_output: Option<ValueId>,
    /// Total bytes this stage writes to `out_varyings` — the sum of every
    /// Location-decorated `Output` varying's size, in Location order. For a
    /// VS this is the per-vertex interpolant stride the rasterizer must
    /// allocate; the daemon reads it to size `in_varyings` for the FS rather
    /// than trusting a client-supplied count. 0 when the stage emits no
    /// Location varyings (gl_Position-only VS, or an FS).
    pub varying_output_bytes: u32,
}

/// Shader stage.
///
/// Tier-2 v1 supports three stages; tessellation +
/// geometry + mesh are out of scope per the renderer
/// spec's non-goals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaderStage {
    /// Vertex stage (per-vertex shader execution).
    Vertex,
    /// Fragment stage (per-pixel shader execution).
    Fragment,
    /// Compute stage (per-workgroup-invocation).
    Compute,
    /// Ray generation stage (`RayGenerationKHR`).
    RayGeneration,
    /// Closest hit stage (`ClosestHitKHR`).
    ClosestHit,
    /// Miss stage (`MissKHR`).
    Miss,
    /// Any-hit stage (`AnyHitKHR`).
    AnyHit,
    /// Intersection stage (`IntersectionKHR`).
    Intersection,
    /// Callable stage (`CallableKHR`).
    Callable,
}

/// SPIR-V stage built-ins recognised by atrium-spv-ir.
///
/// The frontend identifies these by their `Decoration::BuiltIn`
/// annotation on a SPIR-V `OpVariable`; uses of such variables
/// lower to `Op::LoadBuiltin(kind)` instead of going through
/// memory.  Each backend maps a builtin onto whichever stage-
/// ABI parameter carries that value (e.g. WorkgroupId on
/// Compute → params[3..6]).
///
/// Vector-typed builtins (WorkgroupId, LocalInvocationId,
/// GlobalInvocationId) load as a 3-lane `uint` vector;
/// scalar builtins (VertexIndex, InstanceIndex) load as a
/// single `uint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinKind {
    /// `gl_WorkgroupID` (Compute only).  uvec3.
    WorkgroupId,
    /// `gl_NumWorkGroups` (Compute only).  uvec3.
    NumWorkgroups,
    /// `gl_LocalInvocationID` (Compute only).  uvec3.
    LocalInvocationId,
    /// `gl_GlobalInvocationID` (Compute only).  uvec3.
    /// Equal to `WorkgroupId * gl_WorkGroupSize + LocalInvocationID`.
    GlobalInvocationId,
    /// `gl_WorkGroupSize` (Compute only).  uvec3.  Equal to
    /// the SPIR-V OpExecutionMode LocalSize -- so this is
    /// effectively a compile-time constant the backends fold
    /// in from `func.local_size`.
    WorkgroupSize,
    /// `gl_LocalInvocationIndex` (Compute only).  uint.
    /// Linearised index of the invocation within its
    /// workgroup, formed as
    ///   lid.z * (LocalSize.x * LocalSize.y)
    /// + lid.y *  LocalSize.x
    /// + lid.x
    /// Backends fold the LocalSize constants in -- the
    /// formula collapses to a single mov when LocalSize is
    /// (N, 1, 1).
    LocalInvocationIndex,
    /// `gl_VertexIndex` (Vertex only).  uint.
    VertexIndex,
    /// `gl_InstanceIndex` (Vertex only).  uint.
    InstanceIndex,
    /// `gl_BaseInstance` (Vertex only).  uint.  The `firstInstance`
    /// argument of the draw; 0 for a direct (non-indirect) draw.
    /// Slang lowers `gl_InstanceIndex` to `InstanceIndex +
    /// BaseInstance`, so the VS reads this even for a simple
    /// instanced draw.
    BaseInstance,
    /// `gl_BaseVertex` (Vertex only).  uint.  The `firstVertex`
    /// argument; 0 for a direct draw.  Companion to BaseInstance
    /// in Slang's `gl_VertexIndex` lowering.
    BaseVertex,
    /// `gl_DrawID` (`DrawIndex`, Vertex only).  i32/u32.
    DrawIndex,
    /// `gl_FrontFacing` (Fragment only).  Bool, materialised as
    /// an i32 (1 = front-facing, 0 = back) so it feeds OpSelect
    /// and integer comparisons directly.  The rasterizer derives
    /// it per-triangle from the screen-space winding vs the
    /// pipeline's `VkFrontFace` and passes it as the FS entry's
    /// trailing `front_facing` parameter.
    FrontFacing,
    /// `gl_PrimitiveID` (Fragment only).  uint -- the 0-based
    /// index of the primitive (triangle / line / point) the
    /// fragment belongs to within the draw.  The rasterizer
    /// supplies it as the FS entry's trailing `primitive_id`
    /// parameter.
    PrimitiveId,
    /// `gl_ViewIndex` (Vertex / Fragment, Multiview).  i32/u32.
    ViewIndex,
    /// `gl_FragCoord` (Fragment only).  vec4 (window-space x, y,
    /// depth z, 1/w).  Unlike the per-primitive fragment builtins
    /// above, this varies per pixel: the rasterizer passes the
    /// current fragment's coordinate as the FS entry's `frag_coord`
    /// {x, y, z, w} parameters, and the backend materialises the
    /// load as a 4-lane vector straight from them.
    FragCoord,
    /// `gl_HelperInvocation` (Fragment only).  bool.
    HelperInvocation,
    /// `gl_SubgroupSize` (Compute).  uint.  Only produced with
    /// `native_subgroups`; the default lowering folds it to 1.
    SubgroupSize,
    /// `gl_SubgroupInvocationID` (Compute).  uint.  Native only
    /// (default lowering: 0).
    SubgroupLocalInvocationId,
    /// `gl_SubgroupID` (Compute).  uint.  Native only (default
    /// lowering: `gl_LocalInvocationIndex`).
    SubgroupId,
    /// `(default lowering: the workgroup's invocation count).`
    NumSubgroups,
    /// `gl_SubgroupEqMask` (`uvec4` or `uint64_t`).
    SubgroupEqMask,
    /// `gl_SubgroupGeMask` (`uvec4` or `uint64_t`).
    SubgroupGeMask,
    /// `gl_SubgroupGtMask` (`uvec4` or `uint64_t`).
    SubgroupGtMask,
    /// `gl_SubgroupLeMask` (`uvec4` or `uint64_t`).
    SubgroupLeMask,
    /// `gl_SubgroupLtMask` (`uvec4` or `uint64_t`).
    SubgroupLtMask,
    /// `gl_LaunchIDEXT` (`LaunchIdKHR`), uvec3.
    LaunchId,
    /// `gl_LaunchSizeEXT` (`LaunchSizeKHR`), uvec3.
    LaunchSize,
    /// `gl_WorldRayOriginEXT` (`WorldRayOriginKHR`), vec3.
    WorldRayOrigin,
    /// `gl_WorldRayDirectionEXT` (`WorldRayDirectionKHR`), vec3.
    WorldRayDirection,
    /// `gl_ObjectRayOriginEXT` (`ObjectRayOriginKHR`), vec3.
    ObjectRayOrigin,
    /// `gl_ObjectRayDirectionEXT` (`ObjectRayDirectionKHR`), vec3.
    ObjectRayDirection,
    /// `gl_RayTminEXT` (`RayTminKHR`), f32.
    RayTmin,
    /// `gl_RayTmaxEXT` / `gl_HitTEXT` (`RayTmaxKHR`), f32.
    RayTmax,
    /// `gl_InstanceCustomIndexEXT` (`InstanceCustomIndexKHR`), i32/u32.
    InstanceCustomIndex,
    /// `gl_InstanceID` (`InstanceId`), i32/u32.
    InstanceId,
    /// `gl_HitKindEXT` (`HitKindKHR`), i32/u32.
    HitKind,
    /// `gl_IncomingRayFlagsEXT` (`IncomingRayFlagsKHR`), u32.
    IncomingRayFlags,
    /// `gl_CullMaskEXT` (`CullMaskKHR`), u32.
    CullMask,
    /// `gl_RayGeometryIndexEXT` (`RayGeometryIndexKHR`), u32.
    RayGeometryIndex,
    /// `gl_ObjectToWorldEXT` / `gl_ObjectToWorld3x4EXT` (`ObjectToWorldKHR`).
    ObjectToWorld,
    /// `gl_WorldToObjectEXT` / `gl_WorldToObject3x4EXT` (`WorldToObjectKHR`).
    WorldToObject,
}

// ── Module ──────────────────────────────────────────────────────

/// A compiled SPIR-V module in atrium-spv-ir form.
///
/// One `Module` corresponds to one `vkCreateShaderModule`
/// call. A typical module has 1 entry-point function plus a
/// handful of helper functions (e.g. inlined math); some
/// engines emit larger modules with multiple entry points
/// (e.g. compute + vertex in one binary).
#[derive(Debug, Clone)]
pub struct Module {
    /// Functions defined in this module.
    pub functions: Vec<Function>,
    /// Entry points referencing functions by index into
    /// `functions`.
    pub entry_points: Vec<EntryPoint>,
    /// Uniform-buffer layout (flattened across descriptor
    /// sets — per constraint B5 every uniform is resolved
    /// to a flat byte offset at translate time).
    pub uniforms: Vec<UniformBinding>,
    /// Total size of the push-constant block in bytes.
    /// Capped at 128 by `PhysicalDeviceLimits::maxPushConstantsSize`.
    pub push_constants_size: u32,
    /// Per-vertex inputs (vertex stage only).
    pub vertex_inputs: Vec<VertexInput>,
    /// Inter-stage varyings.
    pub varyings: Vec<Varying>,
}

/// One declared entry point.
#[derive(Debug, Clone)]
pub struct EntryPoint {
    /// Stage.
    pub stage: ShaderStage,
    /// Index into `Module::functions`.
    pub function_index: usize,
    /// Name as declared in SPIR-V (becomes the exported
    /// `atrium_<stage>_main` symbol).
    pub name: String,
}

/// One uniform-buffer binding.
#[derive(Debug, Clone)]
pub struct UniformBinding {
    /// Descriptor set.
    pub set: u32,
    /// Binding within the set.
    pub binding: u32,
    /// Flat byte offset into the daemon-side concatenated
    /// uniforms block at runtime. Frontend computes this
    /// from the descriptor set layout.
    pub offset: u32,
    /// Type of the bound resource.
    pub ty: Type,
    /// Array length for sized descriptor array bindings (`OpTypeArray`), or
    /// `None` for single-element bindings and unbounded runtime arrays.
    pub array_len: Option<u32>,
}

/// One per-vertex input.
#[derive(Debug, Clone)]
pub struct VertexInput {
    /// `layout(location = N)` from GLSL.
    pub location: u32,
    /// Flat byte offset into the per-vertex attribute
    /// block.
    pub offset: u32,
    /// Type (one of the scalar / vector types).
    pub ty: Type,
    /// Decorated `Flat` (fragment inputs).
    pub flat: bool,
    /// Decorated `NoPerspective` (fragment inputs).
    pub noperspective: bool,
}

/// One inter-stage varying.
#[derive(Debug, Clone)]
pub struct Varying {
    /// `layout(location = N)`.
    pub location: u32,
    /// Flat byte offset into the per-pixel varying block
    /// after interpolation.
    pub offset: u32,
    /// Type (scalar / vector).
    pub ty: Type,
}

// ── Shader-ABI version ──────────────────────────────────────────

/// Shader ABI version, propagated to the
/// `ATRIUM_SHADER_METADATA::abi_version` field at compile
/// time and checked by the daemon at dlopen time. See
/// `docs/spec/tier2-renderer.md` §4.3.
///
/// Bump when:
/// - Any of the `atrium_*_main` function signatures change.
/// - The `AtriumShaderMetadata` struct layout changes.
/// - The atrium-spv-runtime API changes.
/// - The uniform / varying / vertex-attr layout rules
///   change.
///
/// Old cached `.so`s become unreachable under the new
/// version directory (constraint F3); next launch
/// recompiles transparently.
///
/// v3 (P2): `.afblob` format v2 adds the `fs_span` entry slot;
/// rotate the cache dir so stale v1 blobs are never read.
///
/// v4 (P4): the vertex entry `atrium_vs_main` gains a trailing
/// `storage_table` parameter (StorageBuffer descriptor-table
/// base), so an instanced VS can read the instance SSBO.  Stale
/// v3 vertex blobs have the old 9-param ABI — rotate the cache.
///
/// v5: robust access (docs/spec/tier2-robust-access.md).  Every
/// StorageBuffer goes through a descriptor table of `{ u64 base,
/// u64 size }` entries (compute `out_buffer` loses its single-binding
/// direct-pointer mode), and generated code checks each SSBO access
/// against `size`.
///
/// v6: a fragment stage's images in several descriptor sets read the
/// table slots `assign_cpu_image_slots` gives them, which the host fills
/// by the same pass; a v5 blob reads slot = binding.
///
/// v7: a fragment stage's `discard` writes [`FS_DISCARD_DEPTH_BITS`] to
/// `out_depth` and returns; a v6 blob only returned, and the host drew
/// the fragment.
///
/// v8: `ImageSampleBias` adds the bias to `TexDesc::implicit_lod`; a v7
/// blob read the bias as the level.  A shader that writes `gl_SampleMask`
/// is refused; a v7 blob wrote it over the colour.
pub const TIER2_SHADER_ABI_VERSION: u32 = 8;

/// What a CPU-tier fragment stage leaves in `out_depth` when it discards
/// (`OpKill` / `OpTerminateInvocation`): a NaN no arithmetic produces
/// (quiet NaNs from arithmetic carry a zero payload). The host drops the
/// fragment, its depth, stencil and colour, when it reads these bits.
pub const FS_DISCARD_DEPTH_BITS: u32 = 0x7FC0_D15C;
//
// History:
//   v1 -- original tier-2 ABI (Arc 1-149).
//   v2 -- Arc 150 carves an 8-byte slot at byte 64 of the
//         compute image-table for the `atrium_barrier`
//         function pointer.  Image-descriptor base shifts
//         from 64 to 72.  Existing cached .so files have the
//         old offset baked in; bumping the ABI version sends
//         them into a different cache directory, forcing
//         transparent recompile on first run.

// ── IR Validation ───────────────────────────────────────────────

/// Maximum push-constant block size allowed by Vulkan `PhysicalDeviceLimits`.
pub const MAX_PUSH_CONSTANTS_SIZE: u32 = 128;

/// Errors returned by [`Module::validate`] and [`Function::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    /// `Module::push_constants_size` exceeds [`MAX_PUSH_CONSTANTS_SIZE`].
    PushConstantsTooLarge(u32),
    /// `EntryPoint::function_index` is out of bounds of `Module::functions`.
    InvalidEntryPointFunction(usize),
    /// `EntryPoint::stage` does not match the target `Function::stage`.
    EntryPointStageMismatch {
        /// Entry point index.
        entry_index: usize,
        /// Target function index.
        function_index: usize,
    },
    /// `Function::entry_block` does not exist in `Function::blocks`.
    MissingEntryBlock(BlockId),
    /// Map key `BlockId` does not match `Block::id`.
    BlockIdMismatch {
        /// Key in `Function::blocks`.
        key: BlockId,
        /// `Block::id`.
        block_id: BlockId,
    },
    /// Duplicate `BlockId` in a block slice.
    DuplicateBlockId(BlockId),
    /// A basic block has no instructions.
    EmptyBlock(BlockId),
    /// A `Phi` instruction appears after a non-`Phi` instruction.
    MisplacedPhi(BlockId),
    /// A terminator instruction appears before the end of the block.
    NonTerminalTerminator(BlockId),
    /// The last instruction of a block is not a terminator.
    MissingTerminator(BlockId),
    /// `BlockKind` header does not match its block terminator (`IfHeader` / `SwitchHeader`).
    InvalidHeaderTerminator(BlockId),
    /// A branch, `BlockKind` merge/continue, or `PhiArm` targets a missing `BlockId`.
    UnknownBlockTarget {
        /// Owning block.
        from: BlockId,
        /// Missing target block.
        target: BlockId,
    },
    /// Duplicate SSA `ValueId` definition within a function.
    DuplicateValueId(ValueId),
    /// Instruction references an SSA `ValueId` with no definition in the function.
    UndefinedValueId {
        /// Owning block.
        block: BlockId,
        /// Undefined SSA id.
        value: ValueId,
    },
    /// Instruction operands or result type violate IR type/lane invariants.
    TypeOrBoundsViolation(BlockId),
}

/// Check block instruction ordering (`Phi`s first, single terminator at end,
/// and header-terminator match) over boolean slices.
#[cfg(any(test, kani))]
fn check_block_inst_order(
    block_id: BlockId,
    is_phi: &[bool],
    is_term: &[bool],
    kind: &BlockKind,
    last_is_branch_cond: bool,
    last_is_switch: bool,
) -> Result<(), ValidationError> {
    if is_phi.is_empty() || is_phi.len() != is_term.len() {
        return Err(ValidationError::EmptyBlock(block_id));
    }
    let last_idx = is_phi.len() - 1;
    let mut seen_non_phi = false;
    for i in 0..is_phi.len() {
        if is_phi[i] {
            if seen_non_phi {
                return Err(ValidationError::MisplacedPhi(block_id));
            }
        } else {
            seen_non_phi = true;
        }
        if i < last_idx && is_term[i] {
            return Err(ValidationError::NonTerminalTerminator(block_id));
        }
    }
    if !is_term[last_idx] {
        return Err(ValidationError::MissingTerminator(block_id));
    }
    match kind {
        BlockKind::IfHeader { .. } if !last_is_branch_cond => {
            return Err(ValidationError::InvalidHeaderTerminator(block_id));
        }
        BlockKind::SwitchHeader { .. } if !last_is_switch => {
            return Err(ValidationError::InvalidHeaderTerminator(block_id));
        }
        _ => {}
    }
    Ok(())
}

/// Validate block-level instruction ordering (`Phi`s first, single terminator at end,
/// and header-terminator match).
pub fn validate_block_structure(block: &Block) -> Result<(), ValidationError> {
    if block.insts.is_empty() {
        return Err(ValidationError::EmptyBlock(block.id));
    }
    let last_idx = block.insts.len() - 1;
    let mut seen_non_phi = false;
    for (i, inst) in block.insts.iter().enumerate() {
        if matches!(inst.op, Op::Phi(_)) {
            if seen_non_phi {
                return Err(ValidationError::MisplacedPhi(block.id));
            }
        } else {
            seen_non_phi = true;
        }
        if i < last_idx && inst.op.is_terminator() {
            return Err(ValidationError::NonTerminalTerminator(block.id));
        }
    }
    let term = &block.insts[last_idx].op;
    if !term.is_terminator() {
        return Err(ValidationError::MissingTerminator(block.id));
    }
    match (&block.kind, term) {
        (BlockKind::IfHeader { .. }, Op::BranchCond { .. })
        | (BlockKind::SwitchHeader { .. }, Op::Switch { .. }) => {}
        (BlockKind::IfHeader { .. }, _) | (BlockKind::SwitchHeader { .. }, _) => {
            return Err(ValidationError::InvalidHeaderTerminator(block.id));
        }
        _ => {}
    }
    Ok(())
}

fn check_vector_extract_types(
    vector_ty: &Type,
    index: u32,
    result_ty: Option<&Type>,
) -> bool {
    let Some((lanes, elem)) = vector_ty.vector_lanes_and_elem() else {
        return false;
    };
    if index >= lanes as u32 {
        return false;
    }
    result_ty.is_none_or(|rt| *rt == elem.scalar_type())
}

fn check_vector_insert_types(
    vector_ty: &Type,
    scalar_ty: &Type,
    index: u32,
    result_ty: Option<&Type>,
) -> bool {
    let Some((lanes, elem)) = vector_ty.vector_lanes_and_elem() else {
        return false;
    };
    if index >= lanes as u32 || *scalar_ty != elem.scalar_type() {
        return false;
    }
    result_ty.is_none_or(|rt| rt == vector_ty)
}

fn check_vector_shuffle_types(
    src1_ty: &Type,
    src2_ty: &Type,
    components: &[u32],
    result_ty: Option<&Type>,
) -> bool {
    let Some((l1, e1)) = src1_ty.vector_lanes_and_elem() else {
        return false;
    };
    let Some((l2, e2)) = src2_ty.vector_lanes_and_elem() else {
        return false;
    };
    if e1 != e2 {
        return false;
    }
    let total_lanes = (l1 as u32) + (l2 as u32);
    for &c in components {
        if c != u32::MAX && c >= total_lanes {
            return false;
        }
    }
    if let Some(res) = result_ty {
        let Some((rl, re)) = res.vector_lanes_and_elem() else {
            return false;
        };
        if re != e1 || components.len() != rl as usize {
            return false;
        }
    }
    true
}

fn check_select_types(
    cond_ty: &Type,
    t_ty: &Type,
    f_ty: &Type,
    result_ty: Option<&Type>,
) -> bool {
    matches!(cond_ty, Type::Bool)
        && t_ty == f_ty
        && result_ty.is_none_or(|rt| rt == t_ty)
}

fn check_return_types(
    ret_val_ty: Option<&Type>,
    return_type: &Type,
) -> bool {
    match ret_val_ty {
        None => matches!(return_type, Type::Void),
        Some(vt) => !matches!(return_type, Type::Void) && vt == return_type,
    }
}

#[cfg(any(test, kani))]
fn check_ssa_defs_and_uses(
    block_id: BlockId,
    defs: &[u32],
    uses: &[u32],
) -> Result<(), ValidationError> {
    for i in 0..defs.len() {
        for j in (i + 1)..defs.len() {
            if defs[i] == defs[j] {
                return Err(ValidationError::DuplicateValueId(ValueId(defs[i])));
            }
        }
    }
    for &u in uses {
        if !defs.contains(&u) {
            return Err(ValidationError::UndefinedValueId {
                block: block_id,
                value: ValueId(u),
            });
        }
    }
    Ok(())
}

/// Validate local operand types, lane indices, and terminator return types for `inst`.
pub fn validate_inst_types_and_bounds(
    block_id: BlockId,
    inst: &Inst,
    return_type: &Type,
) -> Result<(), ValidationError> {
    let err = || Err(ValidationError::TypeOrBoundsViolation(block_id));
    let res_ty = inst.result.as_ref().map(|r| &r.ty);
    match &inst.op {
        Op::VectorExtract { vector, index } => {
            if !check_vector_extract_types(&vector.ty, *index, res_ty) {
                return err();
            }
        }
        Op::VectorInsert { vector, scalar, index } => {
            if !check_vector_insert_types(&vector.ty, &scalar.ty, *index, res_ty) {
                return err();
            }
        }
        Op::VectorShuffle { src1, src2, components } => {
            if !check_vector_shuffle_types(&src1.ty, &src2.ty, components, res_ty) {
                return err();
            }
        }
        Op::Select { cond, t_val, f_val } => {
            if !check_select_types(&cond.ty, &t_val.ty, &f_val.ty, res_ty) {
                return err();
            }
        }
        Op::BranchCond { cond, .. } => {
            if cond.ty != Type::Bool {
                return err();
            }
        }
        Op::Switch { selector, .. } => {
            if !selector.ty.is_int() {
                return err();
            }
        }
        Op::Return => {
            if !check_return_types(None, return_type) {
                return err();
            }
        }
        Op::ReturnValue(v) if !check_return_types(Some(&v.ty), return_type) => {
            return err();
        }
        _ => {}
    }
    Ok(())
}

fn check_block_targets<F>(block: &Block, has_block: F) -> Result<(), ValidationError>
where
    F: Fn(BlockId) -> bool,
{
    match block.kind {
        BlockKind::IfHeader { merge } | BlockKind::SwitchHeader { merge } => {
            if !has_block(merge) {
                return Err(ValidationError::UnknownBlockTarget { from: block.id, target: merge });
            }
        }
        BlockKind::LoopHeader { merge, continue_ } => {
            if !has_block(merge) {
                return Err(ValidationError::UnknownBlockTarget { from: block.id, target: merge });
            }
            if !has_block(continue_) {
                return Err(ValidationError::UnknownBlockTarget { from: block.id, target: continue_ });
            }
        }
        BlockKind::Linear | BlockKind::Merge => {}
    }
    for inst in &block.insts {
        match &inst.op {
            Op::Branch(target) => {
                if !has_block(*target) {
                    return Err(ValidationError::UnknownBlockTarget {
                        from: block.id,
                        target: *target,
                    });
                }
            }
            Op::BranchCond { t_block, f_block, .. } => {
                if !has_block(*t_block) {
                    return Err(ValidationError::UnknownBlockTarget {
                        from: block.id,
                        target: *t_block,
                    });
                }
                if !has_block(*f_block) {
                    return Err(ValidationError::UnknownBlockTarget {
                        from: block.id,
                        target: *f_block,
                    });
                }
            }
            Op::Switch { cases, default, .. } => {
                for &(_, target) in cases {
                    if !has_block(target) {
                        return Err(ValidationError::UnknownBlockTarget {
                            from: block.id,
                            target,
                        });
                    }
                }
                if !has_block(*default) {
                    return Err(ValidationError::UnknownBlockTarget {
                        from: block.id,
                        target: *default,
                    });
                }
            }
            Op::Phi(arms) => {
                for arm in arms {
                    if !has_block(arm.from) {
                        return Err(ValidationError::UnknownBlockTarget {
                            from: block.id,
                            target: arm.from,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Validate a function given as a slice of [`Block`]s (deterministic, no `HashMap` needed).
pub fn validate_function_blocks(
    entry_block: BlockId,
    params: &[Value],
    return_type: &Type,
    blocks: &[Block],
) -> Result<(), ValidationError> {
    let mut block_ids: Vec<u32> = Vec::with_capacity(blocks.len());
    for b in blocks {
        if block_ids.contains(&b.id.0) {
            return Err(ValidationError::DuplicateBlockId(b.id));
        }
        block_ids.push(b.id.0);
    }
    if !block_ids.contains(&entry_block.0) {
        return Err(ValidationError::MissingEntryBlock(entry_block));
    }

    let mut defs: Vec<u32> = Vec::with_capacity(params.len());
    for p in params {
        if defs.contains(&p.id.0) {
            return Err(ValidationError::DuplicateValueId(p.id));
        }
        defs.push(p.id.0);
    }
    for b in blocks {
        validate_block_structure(b)?;
        check_block_targets(b, |target| block_ids.contains(&target.0))?;
        for inst in &b.insts {
            validate_inst_types_and_bounds(b.id, inst, return_type)?;
            if let Some(res) = &inst.result {
                if defs.contains(&res.id.0) {
                    return Err(ValidationError::DuplicateValueId(res.id));
                }
                defs.push(res.id.0);
            }
        }
    }

    let mut refs = Vec::new();
    for b in blocks {
        for inst in &b.insts {
            refs.clear();
            inst.op.referenced_value_ids(&mut refs);
            for id in &refs {
                if !defs.contains(&id.0) {
                    return Err(ValidationError::UndefinedValueId {
                        block: b.id,
                        value: *id,
                    });
                }
            }
        }
    }
    Ok(())
}

/// Bytes of a uniform block a shader may reach (Vulkan's
/// `maxUniformBufferRange`, as the ICD advertises it). Uniform loads are
/// not bounds-checked: the frontend refuses an access chain that can reach
/// past this many bytes of its block, and the host always passes at least
/// this many bytes (zero past the bound buffer).
pub const UNIFORM_BLOCK_RANGE: u32 = 16384;

/// Uniform blocks one vertex or fragment stage may read on the CPU tiers:
/// Vulkan's required minimum of `maxPerStageDescriptorUniformBuffers`. Each
/// takes [`UNIFORM_BLOCK_RANGE`] bytes of the stage's `uniforms` argument
/// ([`Function::uniform_block_offset`]). The arm64 backend's constant load
/// offsets reach 64 KiB past the argument, and it refuses a load past that
/// by name.
pub const MAX_STAGE_UNIFORM_BLOCKS: u32 = 12;

/// Bytes of the push-constant block a shader may reach (Vulkan's
/// `maxPushConstantsSize`, as the ICD advertises it); bounded the same way
/// as [`UNIFORM_BLOCK_RANGE`].
pub const PUSH_CONSTANT_RANGE: u32 = 128;

/// Colour attachments a fragment shader can write: its `out_color`
/// argument holds this many slots of four 32-bit lanes, Location L at
/// byte `L * 16`. Every caller passes a buffer of
/// [`FS_OUT_COLOR_FLOATS`] floats.
pub const FS_OUT_COLOR_SLOTS: u32 = 8;

/// Floats in a fragment shader's `out_color` buffer.
pub const FS_OUT_COLOR_FLOATS: usize = FS_OUT_COLOR_SLOTS as usize * 4;

/// Byte offset of a fragment shader's uniform-buffer block inside its
/// `uniforms` argument when that argument is the descriptor table, that is
/// when the shader samples an image or takes a derivative
/// ([`Function::fs_uniforms_is_descriptor_table`]). The table's helper
/// pointers and descriptor slots fill the bytes below it, so it leaves room
/// for [`FS_TABLE_MAX_SLOTS_WITH_UBO`] slots of 16 bytes after the 80-byte
/// helper block. A fragment shader that does neither reads its uniform
/// block at offset 0, as before.
pub const FS_UNIFORMS_UBO_BASE: u32 = 80 + 16 * FS_TABLE_MAX_SLOTS_WITH_UBO;

/// Descriptor slots (highest binding + 1) a fragment shader's table may
/// use when the uniform block sits at [`FS_UNIFORMS_UBO_BASE`].
pub const FS_TABLE_MAX_SLOTS_WITH_UBO: u32 = 64;

impl Function {
    /// True when this fragment function's `uniforms` argument is the
    /// runtime descriptor table (helper pointers, then one slot per
    /// binding): it reads an image handle or takes a derivative, both of
    /// which go through that table. Its uniform block then starts at
    /// [`FS_UNIFORMS_UBO_BASE`] instead of offset 0. Always false for
    /// other stages.
    pub fn fs_uniforms_is_descriptor_table(&self) -> bool {
        self.stage == ShaderStage::Fragment
            && self.blocks.values().flat_map(|b| &b.insts).any(|i| {
                matches!(
                    i.op,
                    Op::ImageHandle { .. } | Op::ImageHandleIndexed { .. } | Op::Derivative { .. }
                )
            })
    }

    /// The uniform blocks a CPU-tier stage reads, as `(set, binding)` in
    /// ascending order: block `k` of a stage is at
    /// [`Function::uniform_block_offset`] in that stage's `uniforms`
    /// argument, and the host lays the bound buffers out in this order.
    pub fn uniform_block_order(&self) -> Vec<(u32, u32)> {
        let mut order: Vec<(u32, u32)> = self.ubo_bindings.values().copied().collect();
        order.sort_unstable();
        order.dedup();
        order
    }

    /// Byte offset, in the stage's `uniforms` argument on the CPU tiers, of
    /// the uniform block that variable `id` names: the block's place in
    /// [`Function::uniform_block_order`] times [`UNIFORM_BLOCK_RANGE`], past
    /// [`FS_UNIFORMS_UBO_BASE`] when that argument is the descriptor table.
    /// `None` for an id that is not a uniform block variable.
    pub fn uniform_block_offset(&self, id: u32) -> Option<u32> {
        let key = self.ubo_bindings.get(&id)?;
        let slot = self.uniform_block_order().iter().position(|b| b == key)?;
        let base = if self.fs_uniforms_is_descriptor_table() { FS_UNIFORMS_UBO_BASE } else { 0 };
        u32::try_from(slot).ok()?
            .checked_mul(UNIFORM_BLOCK_RANGE)?
            .checked_add(base)
    }

    /// Validate structural, CFG, SSA def-use, and type/lane-bounds invariants.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !self.blocks.contains_key(&self.entry_block) {
            return Err(ValidationError::MissingEntryBlock(self.entry_block));
        }
        for (&key, block) in &self.blocks {
            if block.id != key {
                return Err(ValidationError::BlockIdMismatch {
                    key,
                    block_id: block.id,
                });
            }
        }

        let mut defs: std::collections::HashSet<ValueId> =
            std::collections::HashSet::with_capacity(self.params.len());
        for p in &self.params {
            if !defs.insert(p.id) {
                return Err(ValidationError::DuplicateValueId(p.id));
            }
        }
        for block in self.blocks.values() {
            validate_block_structure(block)?;
            check_block_targets(block, |target| self.blocks.contains_key(&target))?;
            for inst in &block.insts {
                validate_inst_types_and_bounds(block.id, inst, &self.return_type)?;
                if let Some(res) = &inst.result {
                    if !defs.insert(res.id) {
                        return Err(ValidationError::DuplicateValueId(res.id));
                    }
                }
            }
        }

        let mut refs = Vec::new();
        for block in self.blocks.values() {
            for inst in &block.insts {
                refs.clear();
                inst.op.referenced_value_ids(&mut refs);
                for id in &refs {
                    if !defs.contains(id) {
                        return Err(ValidationError::UndefinedValueId {
                            block: block.id,
                            value: *id,
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

impl Module {
    /// Validate module-level limits, entry points, and every function.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.push_constants_size > MAX_PUSH_CONSTANTS_SIZE {
            return Err(ValidationError::PushConstantsTooLarge(self.push_constants_size));
        }
        for (idx, ep) in self.entry_points.iter().enumerate() {
            let Some(func) = self.functions.get(ep.function_index) else {
                return Err(ValidationError::InvalidEntryPointFunction(ep.function_index));
            };
            if func.stage != ep.stage {
                return Err(ValidationError::EntryPointStageMismatch {
                    entry_index: idx,
                    function_index: ep.function_index,
                });
            }
        }
        for func in &self.functions {
            func.validate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn val(id: u32, ty: Type) -> Value {
        Value { id: ValueId(id), ty }
    }

    fn inst(op: Op, result: Option<Value>) -> Inst {
        Inst { op, result, source_spirv_offset: 0 }
    }

    fn simple_func(blocks: Vec<Block>, params: Vec<Value>, return_type: Type) -> Function {
        let map = blocks.into_iter().map(|b| (b.id, b)).collect();
        Function {
            name: "main".into(),
            stage: ShaderStage::Compute,
            params,
            return_type,
            entry_block: BlockId(0),
            blocks: map,
            local_size: None,
            ssbo_bindings: HashMap::new(),
            ubo_bindings: HashMap::new(),
            descriptor_arrays: Vec::new(),
            workgroup_size: 0,
            scratch_bytes: 0,
            workgroup_var_offset: HashMap::new(),
            output_varying_byte_offset: HashMap::new(),
            input_varying_byte_offset: HashMap::new(),
            frag_depth_output: None,
            sample_mask_output: None,
            varying_output_bytes: 0,
        }
    }

    #[test]
    fn matrix_and_vector_type_helpers_roundtrip() {
        for cols in 2..=4u8 {
            for rows in 2..=4u8 {
                let m = Type::matrix(cols, rows, VecElement::F32).unwrap();
                assert_eq!(m.matrix_shape(), Some((cols, rows, VecElement::F32)));
                let col_ty = m.matrix_col_type().unwrap();
                assert_eq!(col_ty.vector_lanes_and_elem(), Some((rows, VecElement::F32)));
                assert_eq!(Type::vector(rows, VecElement::F32), Some(col_ty));
            }
        }
        assert!(Type::matrix(1, 4, VecElement::F32).is_none());
        assert!(Type::matrix(4, 5, VecElement::F32).is_none());
        assert!(Type::vector(1, VecElement::I32).is_none());
        assert!(Type::vector(5, VecElement::I32).is_none());
    }

    #[test]
    fn valid_module_and_fuse_fma_preserve_invariants() {
        let a = val(0, Type::F32);
        let b = val(1, Type::F32);
        let c = val(2, Type::F32);
        let mul = val(3, Type::F32);
        let add = val(4, Type::F32);
        let blk = Block {
            id: BlockId(0),
            kind: BlockKind::Linear,
            insts: vec![
                inst(Op::FMul(a.clone(), b.clone()), Some(mul.clone())),
                inst(Op::FAdd(mul, c.clone()), Some(add.clone())),
                inst(Op::ReturnValue(add), None),
            ],
        };
        let mut module = Module {
            functions: vec![simple_func(vec![blk], vec![a, b, c], Type::F32)],
            entry_points: vec![EntryPoint {
                stage: ShaderStage::Compute,
                function_index: 0,
                name: "main".into(),
            }],
            uniforms: Vec::new(),
            push_constants_size: 128,
            vertex_inputs: Vec::new(),
            varyings: Vec::new(),
        };
        assert_eq!(module.validate(), Ok(()));
        fuse_fma(&mut module);
        assert_eq!(module.validate(), Ok(()));
        let insts = &module.functions[0].blocks[&BlockId(0)].insts;
        assert_eq!(insts.len(), 2);
        assert!(matches!(insts[0].op, Op::Fma(..)));
    }

    fn fragment_with_images(ops: Vec<Op>) -> Module {
        let ty = Type::SampledImage(ImageDimensionality::Dim2D);
        let mut insts: Vec<Inst> = ops.into_iter().zip(0u32..)
            .map(|(op, k)| inst(op, Some(val(k, ty.clone())))).collect();
        insts.push(inst(Op::Return, None));
        let blk = Block { id: BlockId(0), kind: BlockKind::Linear, insts };
        let mut f = simple_func(vec![blk], Vec::new(), Type::Void);
        f.stage = ShaderStage::Fragment;
        Module {
            functions: vec![f],
            entry_points: vec![EntryPoint {
                stage: ShaderStage::Fragment, function_index: 0, name: "main".into(),
            }],
            uniforms: Vec::new(),
            push_constants_size: 0,
            vertex_inputs: Vec::new(),
            varyings: Vec::new(),
        }
    }

    fn image_keys(m: &Module) -> Vec<(u32, u32)> {
        m.functions[0].blocks[&BlockId(0)].insts.iter().filter_map(|i| match i.op {
            Op::ImageHandle { set, binding } => Some((set, binding)),
            _ => None,
        }).collect()
    }

    #[test]
    fn cpu_image_slots_tell_sets_apart() {
        let h = |set, binding| Op::ImageHandle { set, binding };
        // One set: slots are its bindings, nothing rewritten.
        let mut one = fragment_with_images(vec![h(1, 3), h(1, 0)]);
        assert_eq!(assign_cpu_image_slots(&mut one), Ok(ImageSlots::OneSet(1)));
        assert_eq!(image_keys(&one), vec![(1, 3), (1, 0)]);
        // Two sets: (set, binding) order, each handle at its slot in set 0.
        let mut two = fragment_with_images(vec![h(1, 1), h(0, 1), h(1, 0), h(0, 1)]);
        let want = vec![
            ImageSlot { set: 0, binding: 1, slot: 0 },
            ImageSlot { set: 1, binding: 0, slot: 1 },
            ImageSlot { set: 1, binding: 1, slot: 2 },
        ];
        assert_eq!(assign_cpu_image_slots(&mut two), Ok(ImageSlots::Remapped(want)));
        assert_eq!(image_keys(&two), vec![(0, 2), (0, 0), (0, 1), (0, 0)]);
        // A descriptor array beside another set's image is refused.
        let index = val(99, Type::U32);
        let mut arr = fragment_with_images(vec![h(0, 1), Op::ImageHandleIndexed {
            set: 1, binding: 0, array_index: index, non_uniform: false,
        }]);
        assert!(assign_cpu_image_slots(&mut arr).is_err());
        // Several sets beside another stage's entry point are refused;
        // one set there keeps its bindings.
        let mut both = fragment_with_images(vec![h(0, 1), h(1, 1)]);
        both.entry_points.push(EntryPoint {
            stage: ShaderStage::Vertex, function_index: 0, name: "vs".into(),
        });
        assert!(assign_cpu_image_slots(&mut both).is_err());
        assert_eq!(image_keys(&both), vec![(0, 1), (1, 1)]);
        let mut both_one = fragment_with_images(vec![h(1, 1), h(1, 0)]);
        both_one.entry_points.push(EntryPoint {
            stage: ShaderStage::Vertex, function_index: 0, name: "vs".into(),
        });
        assert_eq!(assign_cpu_image_slots(&mut both_one), Ok(ImageSlots::OneSet(1)));
        // A vertex stage is left alone.
        let mut vs = fragment_with_images(vec![h(0, 1), h(1, 1)]);
        vs.entry_points[0].stage = ShaderStage::Vertex;
        assert_eq!(assign_cpu_image_slots(&mut vs), Ok(ImageSlots::OneSet(0)));
        assert_eq!(image_keys(&vs), vec![(0, 1), (1, 1)]);
    }

    #[test]
    fn validator_rejects_structural_cfg_ssa_and_type_errors() {
        let v0 = val(0, Type::Vec2(VecElement::F32));
        let bad_extract = Block {
            id: BlockId(0),
            kind: BlockKind::Linear,
            insts: vec![
                inst(Op::VectorExtract { vector: v0.clone(), index: 2 }, Some(val(1, Type::F32))),
                inst(Op::Return, None),
            ],
        };
        assert_eq!(
            simple_func(vec![bad_extract], vec![v0.clone()], Type::Void).validate(),
            Err(ValidationError::TypeOrBoundsViolation(BlockId(0)))
        );

        let misplaced_phi = Block {
            id: BlockId(0),
            kind: BlockKind::Merge,
            insts: vec![
                inst(Op::ConstNull, Some(val(1, Type::F32))),
                inst(Op::Phi(vec![PhiArm { from: BlockId(0), value: val(1, Type::F32) }]), Some(val(2, Type::F32))),
                inst(Op::Return, None),
            ],
        };
        assert_eq!(
            simple_func(vec![misplaced_phi], vec![], Type::Void).validate(),
            Err(ValidationError::MisplacedPhi(BlockId(0)))
        );

        let undef_use = Block {
            id: BlockId(0),
            kind: BlockKind::Linear,
            insts: vec![inst(Op::ReturnValue(val(99, Type::F32)), None)],
        };
        assert_eq!(
            simple_func(vec![undef_use], vec![], Type::F32).validate(),
            Err(ValidationError::UndefinedValueId {
                block: BlockId(0),
                value: ValueId(99),
            })
        );

        let dup_def = Block {
            id: BlockId(0),
            kind: BlockKind::Linear,
            insts: vec![
                inst(Op::ConstNull, Some(val(0, Type::F32))),
                inst(Op::Return, None),
            ],
        };
        assert_eq!(
            simple_func(vec![dup_def], vec![val(0, Type::F32)], Type::Void).validate(),
            Err(ValidationError::DuplicateValueId(ValueId(0)))
        );

        let m_bad_pc = Module {
            functions: vec![],
            entry_points: vec![],
            uniforms: vec![],
            push_constants_size: MAX_PUSH_CONSTANTS_SIZE + 4,
            vertex_inputs: vec![],
            varyings: vec![],
        };
        assert_eq!(
            m_bad_pc.validate(),
            Err(ValidationError::PushConstantsTooLarge(MAX_PUSH_CONSTANTS_SIZE + 4))
        );
    }

    #[test]
    fn referenced_value_ids_covers_multi_operand_ops() {
        let v = |id| val(id, Type::F32);
        let op = Op::RayQueryInitialize {
            ray_query: v(1),
            accel_struct: v(2),
            ray_flags: v(3),
            cull_mask: v(4),
            origin: v(5),
            t_min: v(6),
            direction: v(7),
            t_max: v(8),
        };
        let mut ids = Vec::new();
        op.referenced_value_ids(&mut ids);
        assert_eq!(ids, (1..=8).map(ValueId).collect::<Vec<_>>());
    }

    #[test]
    fn slice_validation_helpers_match_function_validator() {
        let p = val(0, Type::Bool);
        let b0 = Block {
            id: BlockId(0),
            kind: BlockKind::IfHeader { merge: BlockId(1) },
            insts: vec![inst(
                Op::BranchCond {
                    cond: p.clone(),
                    t_block: BlockId(1),
                    f_block: BlockId(1),
                },
                None,
            )],
        };
        let b1 = Block {
            id: BlockId(1),
            kind: BlockKind::Merge,
            insts: vec![inst(Op::Return, None)],
        };
        assert_eq!(
            validate_function_blocks(BlockId(0), &[p], &Type::Void, &[b0, b1]),
            Ok(())
        );
        assert_eq!(
            check_block_inst_order(
                BlockId(0),
                &[false, true],
                &[false, true],
                &BlockKind::Linear,
                false,
                false,
            ),
            Err(ValidationError::MisplacedPhi(BlockId(0)))
        );
        assert_eq!(
            check_ssa_defs_and_uses(BlockId(0), &[1, 1], &[1]),
            Err(ValidationError::DuplicateValueId(ValueId(1)))
        );
        assert_eq!(
            check_ssa_defs_and_uses(BlockId(0), &[1], &[2]),
            Err(ValidationError::UndefinedValueId {
                block: BlockId(0),
                value: ValueId(2),
            })
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn any_vec_elem() -> VecElement {
        match kani::any::<u8>() % 11 {
            0 => VecElement::F16,
            1 => VecElement::F32,
            2 => VecElement::F64,
            3 => VecElement::I8,
            4 => VecElement::U8,
            5 => VecElement::I16,
            6 => VecElement::U16,
            7 => VecElement::I32,
            8 => VecElement::U32,
            9 => VecElement::I64,
            _ => VecElement::U64,
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_matrix_and_vector_type_invariants() {
        let cols: u8 = kani::any();
        let rows: u8 = kani::any();
        let elem = any_vec_elem();

        match Type::matrix(cols, rows, elem) {
            None => {
                assert!(!(2..=4).contains(&cols) || !(2..=4).contains(&rows));
            }
            Some(mat) => {
                assert!((2..=4).contains(&cols) && (2..=4).contains(&rows));
                assert_eq!(mat.matrix_shape(), Some((cols, rows, elem)));
                let col_ty = mat.matrix_col_type().expect("matrix has col type");
                assert_eq!(col_ty.vector_lanes_and_elem(), Some((rows, elem)));
                assert_eq!(Type::vector(rows, elem), Some(col_ty));
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_vector_extract_insert_bounds_and_types() {
        let lanes: u8 = kani::any();
        kani::assume((2..=4).contains(&lanes));
        let elem = any_vec_elem();
        let vec_ty = Type::vector(lanes, elem).expect("2..=4 produces vector type");
        let scalar_ty = elem.scalar_type();
        let index: u32 = kani::any();

        assert_eq!(
            check_vector_extract_types(&vec_ty, index, Some(&scalar_ty)),
            index < lanes as u32
        );
        assert_eq!(
            check_vector_insert_types(&vec_ty, &scalar_ty, index, Some(&vec_ty)),
            index < lanes as u32
        );
        // Non-vector base type must always be rejected.
        assert!(!check_vector_extract_types(&scalar_ty, 0, Some(&scalar_ty)));
        assert!(!check_vector_insert_types(&scalar_ty, &scalar_ty, 0, Some(&scalar_ty)));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_vector_shuffle_lane_bounds() {
        let l1: u8 = kani::any();
        let l2: u8 = kani::any();
        let out_lanes: u8 = kani::any();
        kani::assume((2..=4).contains(&l1));
        kani::assume((2..=4).contains(&l2));
        kani::assume((2..=4).contains(&out_lanes));
        let elem = any_vec_elem();

        let comps_arr: [u32; 4] = kani::any();
        let comps = &comps_arr[..out_lanes as usize];

        let src1_ty = Type::vector(l1, elem).unwrap();
        let src2_ty = Type::vector(l2, elem).unwrap();
        let out_ty = Type::vector(out_lanes, elem).unwrap();
        let total = (l1 as u32) + (l2 as u32);
        let all_in_bounds = comps.iter().all(|&c| c == u32::MAX || c < total);

        assert_eq!(
            check_vector_shuffle_types(&src1_ty, &src2_ty, comps, Some(&out_ty)),
            all_in_bounds
        );
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_validate_block_structure_and_ssa_no_panic() {
        let id0: u32 = kani::any();
        let id1: u32 = kani::any();
        let use0: u32 = kani::any();
        let phi0: bool = kani::any();
        let phi1: bool = kani::any();
        let term0: bool = kani::any();
        let term1: bool = kani::any();
        let is_if: bool = kani::any();
        let last_bc: bool = kani::any();

        let kind = if is_if {
            BlockKind::IfHeader { merge: BlockId(0) }
        } else {
            BlockKind::Linear
        };
        let order_res = check_block_inst_order(
            BlockId(0),
            &[phi0, phi1],
            &[term0, term1],
            &kind,
            last_bc,
            false,
        );
        let expect_order_ok = !term0 && term1 && !(phi1 && !phi0) && (!is_if || last_bc);
        assert_eq!(order_res.is_ok(), expect_order_ok);

        let ssa_res = check_ssa_defs_and_uses(BlockId(0), &[id0, id1], &[use0]);
        let expect_ssa_ok = id0 != id1 && (use0 == id0 || use0 == id1);
        assert_eq!(ssa_res.is_ok(), expect_ssa_ok);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_select_and_return_type_validation() {
        let cond_bool: bool = kani::any();
        let arms_match: bool = kani::any();
        let cond_ty = if cond_bool { Type::Bool } else { Type::I32 };
        let t_ty = Type::F32;
        let f_ty = if arms_match { Type::F32 } else { Type::I32 };

        assert_eq!(
            check_select_types(&cond_ty, &t_ty, &f_ty, Some(&t_ty)),
            cond_bool && arms_match
        );
        assert!(check_return_types(None, &Type::Void));
        assert!(!check_return_types(None, &Type::F32));
        assert!(check_return_types(Some(&Type::F32), &Type::F32));
        assert!(!check_return_types(Some(&Type::F32), &Type::Void));
        assert!(!check_return_types(Some(&Type::I32), &Type::F32));
    }
}
