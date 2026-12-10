//! SPIR-V validator — pre-execution gate for third-party shader uploads.
//!
//! Per `docs/spec/aqueduct-gpu.md` §11 ("Universal sandbox, no escape
//! valve"), every shader must pass static validation before reaching
//! the GPU. This module is the host-side gate that runs at
//! `OP_GPU_SHADER_UPLOAD` time (and at atrium-pkg install time, by
//! linking the same crate from the package tool).
//!
//! ## Scope of this skeleton
//!
//! Phase 2.0 lands the **structural checks** — the cheap, deterministic
//! gates that don't require dataflow analysis:
//!
//! 1. **Magic number + version**: must be SPIR-V, version ≤ 1.6.
//! 2. **Forbidden capabilities**: explicit allowlist; reject
//!    `PhysicalStorageBufferAddresses`, `RayTracing*` (deferred to
//!    Phase 2.2), and anything not on the list.
//! 3. **Forbidden extensions**: reject `SPV_KHR_physical_storage_buffer`,
//!    `SPV_EXT_descriptor_indexing` (until descriptor-buffer story
//!    lands), etc.
//! 4. **Bounded module size**: hard cap so a malformed module can't
//!    DoS the parser.
//!
//! ## Out of scope here (lands in follow-on commits)
//!
//! - Full bounded-loop analysis (constant-bounded OpLoopMerge bodies).
//!   Phase 2.1.
//! - Descriptor-layout cross-check against pipeline declarations.
//!   Phase 2.3.
//! - Cycle detection / IR validation beyond what spirv-val does.
//!   Phase 2.4 — likely lift `spirv-val` from upstream as a build dep
//!   rather than reimplement.
//!
//! ## Why custom validator
//!
//! `spirv-val` from SPIRV-Tools is the obvious thing to link, and we
//! will, eventually. But the structural checks here are tiny, fast,
//! and policy-specific (the forbidden-capability allowlist is an
//! Atrium decision). They run first and reject 99% of attacks at low
//! cost; `spirv-val` follows for the rest. Implementing the cheap
//! gate ourselves means the trust surface is in-house Rust, not a
//! C dependency.
//!
//! ## Threat model assumed by callers
//!
//! - SPIR-V bytes arrive from an **untrusted source** (third-party
//!   app inside a guest VM). Parser must not panic, not OOM, not run
//!   in unbounded time.
//! - A "valid" verdict from this module is necessary but not
//!   sufficient — see follow-on phases. A "reject" verdict is
//!   final: the shader will not be loaded.

#![warn(missing_docs)]

use std::fmt;

/// SPIR-V module magic number (little-endian on most platforms;
/// the spec mandates this exact value in the first word).
pub const SPIRV_MAGIC: u32 = 0x07230203;

/// Maximum SPIR-V module size we accept (16 MiB). Anything larger
/// is rejected at the bytecount check before parsing begins.
pub const MAX_MODULE_BYTES: usize = 16 * 1024 * 1024;

/// SPIR-V instruction opcodes the validator cares about. Subset of
/// the full spec; everything else parses but isn't inspected.
#[allow(missing_docs)]
mod op {
    pub const OP_CAPABILITY:           u16 = 17;
    pub const OP_EXTENSION:            u16 = 10;
    pub const OP_MEMORY_MODEL:         u16 = 14;
    pub const OP_ENTRY_POINT:          u16 = 15;
    pub const OP_EXECUTION_MODE:       u16 = 16;
    pub const OP_TYPE_INT:             u16 = 21;
    pub const OP_TYPE_FLOAT:           u16 = 22;
    pub const OP_TYPE_IMAGE:           u16 = 25;
    pub const OP_TYPE_POINTER:         u16 = 32;
    pub const OP_TYPE_FORWARD_POINTER: u16 = 39;
    pub const OP_LOOP_MERGE:           u16 = 246;
    pub const OP_FUNCTION:             u16 = 54;
    pub const OP_VARIABLE:             u16 = 59;
    pub const OP_DECORATE:             u16 = 71;
    pub const OP_SDOT:                 u16 = rspirv::spirv::Op::SDot as u16;
    pub const OP_UDOT:                 u16 = rspirv::spirv::Op::UDot as u16;
    pub const OP_SUDOT:                u16 = rspirv::spirv::Op::SUDot as u16;
    pub const OP_SDOT_ACC_SAT:         u16 = rspirv::spirv::Op::SDotAccSat as u16;
    pub const OP_UDOT_ACC_SAT:         u16 = rspirv::spirv::Op::UDotAccSat as u16;
    pub const OP_SUDOT_ACC_SAT:        u16 = rspirv::spirv::Op::SUDotAccSat as u16;
    pub const OP_TERMINATE_INVOCATION: u16 = rspirv::spirv::Op::TerminateInvocation as u16;
}

/// SPIR-V `ExecutionModel` codes (spec §3.3) → required capability.
/// Returns the capability code an entry point with this model
/// must declare. `None` for models Atrium doesn't honour (e.g.
/// Kernel — OpenCL-style, outside our Vulkan-shaped sandbox).
fn required_capability_for_model(model: u32, allow_rt_pipeline: bool) -> Option<u32> {
    match model {
        0 => Some(1), // Vertex                   → Shader (1)
        1 => Some(3), // TessellationControl      → Tessellation (3)
        2 => Some(3), // TessellationEvaluation   → Tessellation (3)
        3 => Some(2), // Geometry                 → Geometry (2)
        4 => Some(1), // Fragment                 → Shader (1)
        5 => Some(1), // GLCompute                → Shader (1)
        5313..=5318 if allow_rt_pipeline => Some(4479), // RayTracingKHR stages
        // 6 Kernel — explicitly NOT honoured. Returning None makes
        // the cross-check reject any module declaring it.
        _ => None,
    }
}

/// Human-readable execution-model name for diagnostics.
fn execution_model_name(model: u32) -> &'static str {
    match model {
        0 => "Vertex",
        1 => "TessellationControl",
        2 => "TessellationEvaluation",
        3 => "Geometry",
        4 => "Fragment",
        5 => "GLCompute",
        6 => "Kernel",
        5313 => "RayGenerationKHR",
        5314 => "IntersectionKHR",
        5315 => "AnyHitKHR",
        5316 => "ClosestHitKHR",
        5317 => "MissKHR",
        5318 => "CallableKHR",
        _ => "<unknown>",
    }
}

/// SPIR-V `Decoration` codes we care about (spec §3.20).
#[allow(missing_docs)]
mod decoration {
    pub const BINDING:        u32 = 33;
    pub const DESCRIPTOR_SET: u32 = 34;
}

/// SPIR-V `StorageClass` codes that require descriptor binding
/// (spec §3.7). A variable in any of these classes is a "resource"
/// — the driver looks it up via a descriptor set / binding pair.
/// Without `DescriptorSet + Binding` decorations the driver picks
/// arbitrary slots, opening descriptor-confusion attacks.
///
/// Resource classes:
///   0  UniformConstant (samplers, images, opaque types)
///   2  Uniform (UBO)
///   10 AtomicCounter
///   11 Image (legacy GL_ARB_shader_image_load_store)
///   12 StorageBuffer (SSBO, since SPV 1.3)
///
/// Note: `PushConstant` (9) is NOT in this list — push constants
/// are accessed via a pipeline-layout-level push-constant block,
/// not a descriptor. `Function` (7), `Workgroup` (4), `Private` (6),
/// `Input` (1), `Output` (3) are also excluded — they're not
/// descriptor-backed.
fn resource_storage_class(sc: u32) -> bool {
    matches!(sc, 0 | 2 | 10 | 11 | 12)
}

/// SPIR-V storage classes the validator REJECTS. Defense-in-depth
/// against buffer-device-address: even if the module didn't declare
/// the capability, declaring an `OpTypePointer` with the
/// `PhysicalStorageBuffer` storage class is the giveaway.
fn forbidden_storage_classes() -> &'static [(u32, &'static str)] {
    &[
        (5349, "PhysicalStorageBuffer storage class implies buffer-device-address"),
    ]
}

/// Maximum total instructions per module. Prevents DoS where a
/// validator pass becomes a sink for arbitrary compute. 256K
/// instructions is generous — Mesa-compiled glslang output for a
/// large fragment shader typically lands well below 10K.
pub const MAX_INSTRUCTIONS_PER_MODULE: usize = 256 * 1024;

/// Maximum number of `OpLoopMerge` instructions per module.
/// Heuristic upper bound on loop nesting; legitimate compute
/// shaders virtually never exceed 64 loops total. This is the
/// Phase 2.1 cheap gate for runaway-loop DoS — Phase 2.2 will
/// add proper CFG-based bounded-loop analysis.
pub const MAX_LOOPS_PER_MODULE: usize = 64;

/// Maximum function-definitions per module. A shader with hundreds
/// of functions is either machine-generated for an attack or so
/// pathological it shouldn't pass review anyway.
pub const MAX_FUNCTIONS_PER_MODULE: usize = 1024;

/// Maximum workgroup dimensions and total invocations (Vulkan guaranteed
/// limits / RDNA4 hardware 10-bit local IDs and max 1024 threads/workgroup).
pub const MAX_WORKGROUP_SIZE_X: u32 = 1024;
/// Maximum workgroup Y dimension.
pub const MAX_WORKGROUP_SIZE_Y: u32 = 1024;
/// Maximum workgroup Z dimension.
pub const MAX_WORKGROUP_SIZE_Z: u32 = 64;
/// Maximum total invocations (`x * y * z`) per workgroup.
pub const MAX_WORKGROUP_INVOCATIONS: u32 = 1024;

/// Maximum value accepted in an `OpLoopMerge` `MaxIterations`
/// literal. Loops promising more iterations than this are rejected
/// at validate-time; the GPU timeout would catch them anyway, but
/// rejecting upfront is faster than letting them run to TDR.
///
/// 1<<24 = 16,777,216 — generous for any legitimate compute kernel,
/// tight enough to prevent "max u32" annotations slipping through.
pub const MAX_LOOP_ITERATIONS: u32 = 1 << 24;

/// Policy options controlling optional SPIR-V capabilities and extensions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ValidatorOptions {
    /// Permit `SPV_KHR_ray_tracing` (`RayTracingKHR` capability and RT pipeline stages).
    pub allow_rt_pipeline: bool,
    /// Permit `SPV_KHR_ray_query` (`RayQueryKHR` capability).
    pub allow_ray_query: bool,
    /// Permit buffer-device-address (`PhysicalStorageBufferAddresses`,
    /// `SPV_KHR_physical_storage_buffer`, `PhysicalStorageBuffer64`, and
    /// `PhysicalStorageBuffer` storage class).
    pub allow_bda: bool,
    /// Permit descriptor indexing (`SPV_EXT_descriptor_indexing`,
    /// `DescriptorIndexing`, `ShaderNonUniform`, `RuntimeDescriptorArray`,
    /// and `*ArrayNonUniformIndexing` / `*ArrayDynamicIndexing` capabilities).
    pub allow_descriptor_indexing: bool,
    /// Permit 64-bit integer and 16-bit float capabilities (`Int64`,
    /// `Int64Atomics`, `Float16`, `StorageBuffer16BitAccess`).
    pub allow_shader_i64_f16: bool,
    /// Permit multisampled `OpTypeImage` (`MS = 1`) and `OpImageFetch` (`Sample`).
    pub allow_msaa_4x: bool,
    /// Permit 8-bit/16-bit integer shaders, 8/16-bit storage access, and
    /// `SPV_KHR_integer_dot_product` (`CAPS_SHADER_I8_I16_DOT`).
    pub allow_i8_i16_dot: bool,
    /// Permit `OpTerminateInvocation` / `SPV_KHR_terminate_invocation`
    /// (`CAPS_FULL_GRAPHICS`).
    pub allow_terminate_invocation: bool,
    /// Permit `MultiView`, `InputAttachment`, `SPV_KHR_multiview`, and
    /// `OpTypeImage` with `Dim::SubpassData` (`CAPS_MULTIVIEW_SUBPASS`).
    pub allow_multiview_subpass: bool,
}


/// Validator verdict.
#[derive(Debug)]
pub enum ValidatorError {
    /// Module is smaller than the SPIR-V header (20 bytes).
    TooShort {
        /// Bytes received.
        bytes: usize,
    },
    /// Module exceeds [`MAX_MODULE_BYTES`].
    TooLong {
        /// Bytes received.
        bytes: usize,
        /// Limit enforced.
        cap: usize,
    },
    /// First word didn't match [`SPIRV_MAGIC`].
    BadMagic {
        /// What we saw in the first word.
        got: u32,
    },
    /// SPIR-V version word higher than what we support.
    UnsupportedVersion {
        /// Major.minor packed (e.g. 0x00010600 for 1.6).
        version: u32,
    },
    /// Module declared a forbidden capability.
    ForbiddenCapability {
        /// SPIR-V `Capability` value the module declared.
        capability: u32,
        /// Human-readable reason for the rejection.
        why: &'static str,
    },
    /// Module imported a forbidden extension.
    ForbiddenExtension {
        /// Extension name.
        name: String,
        /// Human-readable reason for the rejection.
        why: &'static str,
    },
    /// Instruction stream is truncated / malformed at the byte level
    /// (word count would read past end-of-module, etc.).
    Truncated {
        /// Word offset where parsing failed.
        word_offset: usize,
    },
    /// Instruction declared zero word-count (would loop forever in
    /// the parser).
    ZeroWordCount {
        /// Word offset of the offending instruction.
        word_offset: usize,
    },
    /// Module exceeds [`MAX_INSTRUCTIONS_PER_MODULE`].
    TooManyInstructions {
        /// Count we hit before bailing.
        count: usize,
        /// Limit enforced.
        cap: usize,
    },
    /// Module exceeds [`MAX_LOOPS_PER_MODULE`].
    TooManyLoops {
        /// Count we hit before bailing.
        count: usize,
        /// Limit enforced.
        cap: usize,
    },
    /// Module exceeds [`MAX_FUNCTIONS_PER_MODULE`].
    TooManyFunctions {
        /// Count we hit before bailing.
        count: usize,
        /// Limit enforced.
        cap: usize,
    },
    /// Module declared an `OpTypePointer` with a forbidden storage
    /// class (buffer-device-address byte-pattern even without the
    /// capability declaration).
    ForbiddenStorageClass {
        /// SPIR-V storage class value.
        storage_class: u32,
        /// Human-readable reason.
        why: &'static str,
    },
    /// `OpLoopMerge` lacks the `MaxIterations` LoopControl bit.
    /// Phase 2.2 requires every loop to carry a producer-supplied
    /// iteration bound — without it the validator cannot prove
    /// termination.
    UnboundedLoop {
        /// Word offset of the offending OpLoopMerge.
        word_offset: usize,
    },
    /// `OpLoopMerge` declared `MaxIterations` exceeding
    /// [`MAX_LOOP_ITERATIONS`].
    LoopIterationsExceedCap {
        /// The literal annotation found.
        annotated: u32,
        /// Limit enforced.
        cap: u32,
    },
    /// A resource-class `OpVariable` is missing required
    /// `DescriptorSet` and/or `Binding` decorations. Without both,
    /// the driver picks slots non-deterministically — a descriptor-
    /// confusion attack vector.
    UnboundResourceVariable {
        /// SPIR-V result-id of the offending variable.
        variable_id: u32,
        /// Storage class (e.g. 12 = StorageBuffer).
        storage_class: u32,
        /// Whether DescriptorSet was missing.
        missing_set: bool,
        /// Whether Binding was missing.
        missing_binding: bool,
    },
    /// `OpEntryPoint` declared an execution model whose required
    /// `Capability` was not declared by any `OpCapability`. Without
    /// the capability declaration, the driver behaviour for this
    /// entry point is undefined.
    EntryPointMissingCapability {
        /// Execution model code (0 = Vertex, 4 = Fragment, etc.).
        execution_model: u32,
        /// Human-readable execution-model name.
        model_name: &'static str,
        /// Required SPIR-V `Capability` code.
        required_capability: u32,
    },
    /// `OpEntryPoint` declared an execution model Atrium doesn't
    /// honour. Currently this is Kernel (6) — OpenCL-style execution
    /// outside the Vulkan-shaped sandbox.
    ForbiddenExecutionModel {
        /// Execution model code.
        execution_model: u32,
        /// Human-readable name.
        model_name: &'static str,
    },
    /// `OpMemoryModel` declared a forbidden addressing or memory model
    /// (e.g. `Physical32`, `Physical64`, `OpenCL`, or unpermitted
    /// `PhysicalStorageBuffer64`).
    ForbiddenMemoryModel {
        /// Addressing model code.
        addressing_model: u32,
        /// Memory model code.
        memory_model: u32,
        /// Human-readable reason.
        why: &'static str,
    },
    /// `OpExecutionMode ... LocalSize` exceeds workgroup bounds or has a
    /// zero dimension.
    WorkgroupSizeExceedsLimit {
        /// LocalSize X.
        x: u32,
        /// LocalSize Y.
        y: u32,
        /// LocalSize Z.
        z: u32,
        /// Maximum total invocations allowed.
        max_invocations: u32,
    },
    /// `OpTypeImage` declared multisampling (`MS >= 1`) when disallowed or unsupported.
    ForbiddenImageMsaa {
        /// `MS` operand value from `OpTypeImage`.
        ms: u32,
        /// Human-readable reason.
        why: &'static str,
    },
    /// `OpTypeInt` or `OpTypeFloat` declared a gated bit width when disallowed.
    ForbiddenScalarType {
        /// SPIR-V opcode (`21` = `OpTypeInt`, `22` = `OpTypeFloat`).
        opcode: u16,
        /// Declared bit width.
        width: u32,
        /// Human-readable reason.
        why: &'static str,
    },
    /// Module used an instruction gated by a missing backend capability.
    ForbiddenInstruction {
        /// SPIR-V instruction opcode.
        opcode: u16,
        /// Human-readable reason.
        why: &'static str,
    },
}

impl fmt::Display for ValidatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ValidatorError::TooShort { bytes } =>
                write!(f, "SPIR-V module too short ({bytes} bytes; need ≥20)"),
            ValidatorError::TooLong { bytes, cap } =>
                write!(f, "SPIR-V module too long ({bytes} bytes; cap {cap})"),
            ValidatorError::BadMagic { got } =>
                write!(f, "bad SPIR-V magic {got:#010x} (expected {SPIRV_MAGIC:#010x})"),
            ValidatorError::UnsupportedVersion { version } =>
                write!(f, "unsupported SPIR-V version {:#010x}", version),
            ValidatorError::ForbiddenCapability { capability, why } =>
                write!(f, "forbidden SPIR-V capability {capability}: {why}"),
            ValidatorError::ForbiddenExtension { name, why } =>
                write!(f, "forbidden SPIR-V extension {name:?}: {why}"),
            ValidatorError::Truncated { word_offset } =>
                write!(f, "SPIR-V instruction at word {word_offset} extends past end of module"),
            ValidatorError::ZeroWordCount { word_offset } =>
                write!(f, "SPIR-V instruction at word {word_offset} has zero word count"),
            ValidatorError::TooManyInstructions { count, cap } =>
                write!(f, "SPIR-V module has too many instructions ({count}; cap {cap})"),
            ValidatorError::TooManyLoops { count, cap } =>
                write!(f, "SPIR-V module has too many OpLoopMerge instructions ({count}; cap {cap})"),
            ValidatorError::TooManyFunctions { count, cap } =>
                write!(f, "SPIR-V module has too many OpFunction definitions ({count}; cap {cap})"),
            ValidatorError::ForbiddenStorageClass { storage_class, why } =>
                write!(f, "forbidden SPIR-V storage class {storage_class}: {why}"),
            ValidatorError::UnboundedLoop { word_offset } =>
                write!(f, "OpLoopMerge at word {word_offset} lacks MaxIterations annotation \
                          (rebuild with bounded-loop emission enabled, e.g. glslang -Os)"),
            ValidatorError::LoopIterationsExceedCap { annotated, cap } =>
                write!(f, "OpLoopMerge declared MaxIterations={annotated} exceeding cap {cap}"),
            ValidatorError::UnboundResourceVariable {
                variable_id, storage_class, missing_set, missing_binding,
            } => {
                let what = match (missing_set, missing_binding) {
                    (true, true)  => "DescriptorSet and Binding",
                    (true, false) => "DescriptorSet",
                    (false, true) => "Binding",
                    (false, false) => "(no decoration missing — bug?)",
                };
                write!(f, "resource OpVariable id={variable_id} \
                          (StorageClass={storage_class}) missing {what} decoration")
            }
            ValidatorError::EntryPointMissingCapability {
                execution_model, model_name, required_capability,
            } => write!(f,
                "OpEntryPoint with execution model {model_name} ({execution_model}) \
                 requires Capability {required_capability} which was not declared"
            ),
            ValidatorError::ForbiddenExecutionModel { execution_model, model_name } =>
                write!(f, "OpEntryPoint declared forbidden execution model \
                          {model_name} ({execution_model})"),
            ValidatorError::ForbiddenMemoryModel { addressing_model, memory_model, why } =>
                write!(f, "forbidden SPIR-V memory model (addressing={addressing_model}, \
                          memory={memory_model}): {why}"),
            ValidatorError::WorkgroupSizeExceedsLimit { x, y, z, max_invocations } =>
                write!(f, "workgroup LocalSize ({x}, {y}, {z}) invalid or exceeds limit \
                          (max ({MAX_WORKGROUP_SIZE_X}, {MAX_WORKGROUP_SIZE_Y}, {MAX_WORKGROUP_SIZE_Z}), \
                          invocations <= {max_invocations})"),
            ValidatorError::ForbiddenImageMsaa { ms, why } =>
                write!(f, "forbidden OpTypeImage MS={ms}: {why}"),
            ValidatorError::ForbiddenScalarType { opcode, width, why } =>
                write!(f, "forbidden SPIR-V scalar type opcode={opcode} width={width}: {why}"),
            ValidatorError::ForbiddenInstruction { opcode, why } =>
                write!(f, "forbidden SPIR-V instruction opcode={opcode}: {why}"),
        }
    }
}
impl std::error::Error for ValidatorError {}

/// Highest SPIR-V version the validator accepts. Bumped as we
/// audit newer features. Format: `0x00<major><minor>00`.
pub const MAX_SUPPORTED_VERSION: u32 = 0x0001_0600; // 1.6

/// SPIR-V Capability codes the validator REJECTS. Sourced from
/// the spec `SPIR-V Capability` enumeration. The allowlist
/// approach (default-deny) is preferable in principle but the
/// SPIR-V capability list is huge; this maintains a deny-list of
/// the ones with documented sandbox-escape implications and
/// allows everything else, with the explicit assumption that
/// spirv-val will catch the long tail when we link it in
/// Phase 2.4.
/// Explicitly named SPIR-V Capability codes with documented sandbox-escape
/// reasons. Any capability not on [`is_allowed_capability`] is also rejected
/// via an explicit allowlist aligned with `atrium-spv-frontend`.
fn forbidden_capabilities() -> &'static [(u32, &'static str)] {
    use rspirv::spirv::Capability as C;
    &[
        (C::PhysicalStorageBufferAddresses as u32,
         "buffer-device-address (PhysicalStorageBufferAddresses) bypasses descriptor-bounded isolation"),
        (C::RayTracingKHR as u32,
         "ray-tracing-pipeline capability not supported by aqueduct-gpu wire"),
        (C::RayQueryKHR as u32,
         "ray-query capability not enabled for active backend"),
        (C::RayTraversalPrimitiveCullingKHR as u32,
         "ray-traversal primitive culling requires ray tracing or ray query"),
        (C::RayTracingNV as u32,
         "ray-tracing-NV vendor extension not supported"),
        (C::RayTracingMotionBlurNV as u32,
         "ray-tracing motion blur NV not supported"),
        (C::RayTracingPositionFetchKHR as u32,
         "ray-tracing position fetch KHR not supported"),
        (5300, // DescriptorIndexing (EXT) / ShaderNonUniform
         "descriptor indexing not supported"),
        (C::RuntimeDescriptorArray as u32,
         "runtime descriptor arrays not supported"),
        (C::Addresses as u32,
         "Addresses capability (OpenCL physical pointers) not supported"),
        (C::GenericPointer as u32,
         "GenericPointer capability not supported"),
        (C::MeshShadingNV as u32,
         "mesh-shading-NV not supported by aqueduct-gpu wire"),
        (C::MeshShadingEXT as u32,
         "mesh-shading-EXT not supported by aqueduct-gpu wire"),
        (C::CooperativeMatrixNV as u32,
         "cooperative-matrix-NV deferred"),
        (C::CooperativeMatrixKHR as u32,
         "cooperative-matrix-KHR deferred"),
        (C::Kernel as u32,
         "Kernel capability (OpenCL-style) not supported by Atrium's Vulkan-shaped sandbox"),
    ]
}

fn is_allowed_capability(cap: u32, opts: &ValidatorOptions) -> bool {
    use rspirv::spirv::Capability as C;
    if cap == C::Matrix as u32
        || cap == C::Shader as u32
        || cap == C::Geometry as u32
        || cap == C::Tessellation as u32
        || cap == C::ImageQuery as u32
        || cap == C::Sampled1D as u32
        || cap == C::Image1D as u32
        || cap == C::SampledBuffer as u32
        || cap == C::ImageBuffer as u32
        || cap == C::SampledCubeArray as u32
        || cap == C::ImageCubeArray as u32
        || cap == C::StorageImageReadWithoutFormat as u32
        || cap == C::StorageImageWriteWithoutFormat as u32
        || cap == C::StorageImageExtendedFormats as u32
        || cap == C::DerivativeControl as u32
        || cap == C::DemoteToHelperInvocation as u32
        || cap == C::ExpectAssumeKHR as u32
        || cap == C::DrawParameters as u32
        || cap == C::GroupNonUniform as u32
        || cap == C::GroupNonUniformVote as u32
        || cap == C::GroupNonUniformArithmetic as u32
        || cap == C::GroupNonUniformBallot as u32
        || cap == C::GroupNonUniformShuffle as u32
        || cap == C::GroupNonUniformShuffleRelative as u32
        || cap == C::GroupNonUniformRotateKHR as u32
        || cap == C::GroupNonUniformClustered as u32
        || cap == C::GroupNonUniformQuad as u32
        || cap == C::FloatControls2 as u32
        || cap == C::AtomicFloat32AddEXT as u32
        || cap == C::AtomicFloat32MinMaxEXT as u32
        || cap == C::ShaderClockKHR as u32
        || cap == C::SubgroupVoteKHR as u32
        || cap == C::SubgroupBallotKHR as u32
        || cap == C::VulkanMemoryModel as u32
        || cap == C::VulkanMemoryModelDeviceScope as u32
    {
        return true;
    }
    if cap == C::RayQueryKHR as u32 {
        return opts.allow_ray_query;
    }
    if cap == C::RayTracingKHR as u32 {
        return opts.allow_rt_pipeline;
    }
    if cap == C::RayCullMaskKHR as u32 {
        return opts.allow_rt_pipeline;
    }
    if cap == C::RayTraversalPrimitiveCullingKHR as u32 {
        return opts.allow_ray_query || opts.allow_rt_pipeline;
    }
    if cap == C::PhysicalStorageBufferAddresses as u32 {
        return opts.allow_bda;
    }
    if opts.allow_descriptor_indexing
        && (cap == 5300 // DescriptorIndexing
            || cap == C::ShaderNonUniform as u32
            || cap == C::RuntimeDescriptorArray as u32
            || cap == C::UniformBufferArrayNonUniformIndexing as u32
            || cap == C::SampledImageArrayNonUniformIndexing as u32
            || cap == C::StorageBufferArrayNonUniformIndexing as u32
            || cap == C::StorageImageArrayNonUniformIndexing as u32
            || cap == C::UniformTexelBufferArrayNonUniformIndexing as u32
            || cap == C::StorageTexelBufferArrayNonUniformIndexing as u32
            || cap == C::UniformBufferArrayDynamicIndexing as u32
            || cap == C::SampledImageArrayDynamicIndexing as u32
            || cap == C::StorageBufferArrayDynamicIndexing as u32
            || cap == C::StorageImageArrayDynamicIndexing as u32
            || cap == C::UniformTexelBufferArrayDynamicIndexing as u32
            || cap == C::StorageTexelBufferArrayDynamicIndexing as u32)
    {
        return true;
    }
    if opts.allow_shader_i64_f16
        && (cap == C::Int64 as u32
            || cap == C::Int64Atomics as u32
            || cap == C::Float16 as u32
            || cap == C::StorageBuffer16BitAccess as u32)
    {
        return true;
    }
    if opts.allow_i8_i16_dot
        && (cap == C::Int8 as u32
            || cap == C::Int16 as u32
            || cap == C::StorageBuffer8BitAccess as u32
            || cap == C::UniformAndStorageBuffer8BitAccess as u32
            || cap == C::StorageBuffer16BitAccess as u32
            || cap == C::UniformAndStorageBuffer16BitAccess as u32
            || cap == C::DotProduct as u32
            || cap == C::DotProductInputAll as u32
            || cap == C::DotProductInput4x8Bit as u32
            || cap == C::DotProductInput4x8BitPacked as u32)
    {
        return true;
    }
    if opts.allow_multiview_subpass
        && (cap == C::MultiView as u32 || cap == C::InputAttachment as u32)
    {
        return true;
    }
    false
}

/// Extension strings the validator REJECTS. SPIR-V extensions are
/// opt-ins; an extension declared in the module enables additional
/// instructions / decorations that may bypass sandbox primitives.
fn forbidden_extensions() -> &'static [(&'static str, &'static str)] {
    &[
        ("SPV_KHR_physical_storage_buffer",
         "physical-storage-buffer extension implies buffer-device-address"),
        ("SPV_EXT_physical_storage_buffer",
         "physical-storage-buffer (EXT) implies buffer-device-address"),
        ("SPV_KHR_ray_tracing",
         "ray-tracing-pipeline extension not supported by aqueduct-gpu wire"),
        ("SPV_KHR_ray_query",
         "ray-query extension not enabled for active backend"),
        ("SPV_NV_ray_tracing",
         "ray-tracing-NV extension not supported"),
        ("SPV_NV_ray_tracing_motion_blur",
         "ray-tracing motion blur NV extension not supported"),
        ("SPV_KHR_ray_tracing_position_fetch",
         "ray-tracing position fetch KHR extension not supported"),
        ("SPV_NV_mesh_shader",
         "mesh-shader-NV extension not supported by aqueduct-gpu wire"),
        ("SPV_EXT_mesh_shader",
         "mesh-shader-EXT extension not supported by aqueduct-gpu wire"),
        ("SPV_EXT_descriptor_indexing",
         "descriptor-indexing extension not supported"),
        ("SPV_KHR_8bit_storage",
         "8-bit storage extension requires CAPS_SHADER_I8_I16_DOT"),
        ("SPV_KHR_16bit_storage",
         "16-bit storage extension requires CAPS_SHADER_I64_F16 or CAPS_SHADER_I8_I16_DOT"),
        ("SPV_KHR_integer_dot_product",
         "integer dot product extension requires CAPS_SHADER_I8_I16_DOT"),
        ("SPV_KHR_terminate_invocation",
         "terminate-invocation extension requires CAPS_FULL_GRAPHICS"),
        ("SPV_KHR_multiview",
         "multiview extension requires CAPS_MULTIVIEW_SUBPASS"),
    ]
}

/// Validate a SPIR-V module with strict default options (no RT pipeline,
/// no ray query, no buffer-device-address). Returns `Ok(())` if all structural
/// and policy checks pass; `Err` with a specific diagnostic otherwise.
pub fn validate_spirv(bytes: &[u8]) -> Result<(), ValidatorError> {
    validate_spirv_with_options(bytes, &ValidatorOptions::default())
}

/// Validate a SPIR-V module, optionally permitting `SPV_KHR_ray_tracing`
/// (`RayTracingKHR` capability and ray-tracing execution models) and
/// `RayQueryKHR` when the active backend supports RT.
pub fn validate_spirv_with_rt_pipeline(
    bytes: &[u8],
    allow_rt_pipeline: bool,
) -> Result<(), ValidatorError> {
    validate_spirv_with_options(
        bytes,
        &ValidatorOptions {
            allow_rt_pipeline,
            allow_ray_query: allow_rt_pipeline,
            ..ValidatorOptions::default()
        },
    )
}

/// Validate a SPIR-V module with explicit [`ValidatorOptions`].
pub fn validate_spirv_with_options(
    bytes: &[u8],
    opts: &ValidatorOptions,
) -> Result<(), ValidatorError> {
    let allow_rt_pipeline = opts.allow_rt_pipeline;
    if bytes.len() > MAX_MODULE_BYTES {
        return Err(ValidatorError::TooLong { bytes: bytes.len(), cap: MAX_MODULE_BYTES });
    }
    if bytes.len() < 20 {
        return Err(ValidatorError::TooShort { bytes: bytes.len() });
    }
    if bytes.len() % 4 != 0 {
        // Non-word-aligned modules are malformed; treat as truncated.
        return Err(ValidatorError::Truncated { word_offset: bytes.len() / 4 });
    }

    // SPIR-V words are little-endian per spec (in practice).
    let words: Vec<u32> = bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();

    // ── Header ────────────────────────────────────────────────────
    if words[0] != SPIRV_MAGIC {
        return Err(ValidatorError::BadMagic { got: words[0] });
    }
    let version = words[1];
    if version > MAX_SUPPORTED_VERSION {
        return Err(ValidatorError::UnsupportedVersion { version });
    }
    // words[2] = generator, words[3] = id bound, words[4] = schema
    // (reserved). Skip — none affect sandbox correctness.

    // ── Instruction walk ─────────────────────────────────────────
    let mut idx = 5usize;
    let caps = forbidden_capabilities();
    let exts = forbidden_extensions();
    let storage_classes = forbidden_storage_classes();

    let mut instruction_count = 0usize;
    let mut loop_count = 0usize;
    let mut function_count = 0usize;

    // Descriptor-binding cross-check state. Decorations and variables
    // can appear in any order in the binary, so we collect both
    // sides in one pass and check after the walk.
    //   resource_vars: variable_id → storage_class
    //   has_set / has_binding: variable_ids that carry the decoration
    let mut resource_vars: Vec<(u32, u32)> = Vec::new();
    let mut has_set:     std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut has_binding: std::collections::HashSet<u32> = std::collections::HashSet::new();

    // Entry-point / capability cross-check state. OpCapability and
    // OpEntryPoint both appear in the early part of a module, but
    // can be interleaved in any order. Collect for post-pass check.
    let mut declared_caps:   std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut entry_models:    Vec<u32> = Vec::new();

    while idx < words.len() {
        let word0 = words[idx];
        let word_count = (word0 >> 16) as usize;
        let opcode = (word0 & 0xFFFF) as u16;

        if word_count == 0 {
            return Err(ValidatorError::ZeroWordCount { word_offset: idx });
        }
        if idx + word_count > words.len() {
            return Err(ValidatorError::Truncated { word_offset: idx });
        }

        instruction_count += 1;
        if instruction_count > MAX_INSTRUCTIONS_PER_MODULE {
            return Err(ValidatorError::TooManyInstructions {
                count: instruction_count, cap: MAX_INSTRUCTIONS_PER_MODULE,
            });
        }

        match opcode {
            op::OP_CAPABILITY => {
                // OpCapability has exactly one operand word.
                if word_count < 2 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let cap = words[idx + 1];
                if !is_allowed_capability(cap, opts) {
                    let why = caps
                        .iter()
                        .find(|(forbid, _)| *forbid == cap)
                        .map(|(_, why)| *why)
                        .unwrap_or("capability not on Atrium shader allowlist");
                    return Err(ValidatorError::ForbiddenCapability {
                        capability: cap,
                        why,
                    });
                }
                declared_caps.insert(cap);
            }
            op::OP_ENTRY_POINT => {
                // OpEntryPoint layout:
                //   word 1: execution_model
                //   word 2: function_id
                //   word 3+: literal name, then interface ids
                if word_count < 3 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                entry_models.push(words[idx + 1]);
            }
            op::OP_EXTENSION => {
                if word_count < 2 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                // OpExtension carries a literal string in remaining
                // words; null-terminated UTF-8 packed little-endian.
                let name_words = &words[idx + 1..idx + word_count];
                let name = read_literal_string(name_words);
                for (forbid, why) in exts {
                    if opts.allow_rt_pipeline && *forbid == "SPV_KHR_ray_tracing" {
                        continue;
                    }
                    if opts.allow_ray_query && *forbid == "SPV_KHR_ray_query" {
                        continue;
                    }
                    if opts.allow_bda && *forbid == "SPV_KHR_physical_storage_buffer" {
                        continue;
                    }
                    if opts.allow_descriptor_indexing && *forbid == "SPV_EXT_descriptor_indexing" {
                        continue;
                    }
                    if opts.allow_i8_i16_dot
                        && matches!(
                            *forbid,
                            "SPV_KHR_8bit_storage"
                                | "SPV_KHR_16bit_storage"
                                | "SPV_KHR_integer_dot_product"
                        )
                    {
                        continue;
                    }
                    if opts.allow_shader_i64_f16 && *forbid == "SPV_KHR_16bit_storage" {
                        continue;
                    }
                    if opts.allow_terminate_invocation && *forbid == "SPV_KHR_terminate_invocation" {
                        continue;
                    }
                    if opts.allow_multiview_subpass && *forbid == "SPV_KHR_multiview" {
                        continue;
                    }
                    if name == *forbid {
                        return Err(ValidatorError::ForbiddenExtension {
                            name, why,
                        });
                    }
                }
            }
            op::OP_MEMORY_MODEL => {
                // OpMemoryModel layout: addressing_model, memory_model (3 words).
                if word_count < 3 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let addr_model = words[idx + 1];
                let mem_model = words[idx + 2];
                use rspirv::spirv::{AddressingModel as AM, MemoryModel as MM};
                let addr_ok = match addr_model {
                    x if x == AM::Logical as u32 => true,
                    x if x == AM::PhysicalStorageBuffer64 as u32 => opts.allow_bda,
                    _ => false,
                };
                if !addr_ok {
                    return Err(ValidatorError::ForbiddenMemoryModel {
                        addressing_model: addr_model,
                        memory_model: mem_model,
                        why: "forbidden addressing model (Physical64/Physical32 or unpermitted PhysicalStorageBuffer64)",
                    });
                }
                if mem_model == MM::OpenCL as u32 {
                    return Err(ValidatorError::ForbiddenMemoryModel {
                        addressing_model: addr_model,
                        memory_model: mem_model,
                        why: "OpenCL memory model not supported",
                    });
                }
            }
            op::OP_EXECUTION_MODE => {
                // OpExecutionMode layout: entry_point_id, mode, [literals].
                if word_count < 3 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let mode = words[idx + 2];
                if mode == rspirv::spirv::ExecutionMode::LocalSize as u32 {
                    if word_count < 6 {
                        return Err(ValidatorError::Truncated { word_offset: idx });
                    }
                    let x = words[idx + 3];
                    let y = words[idx + 4];
                    let z = words[idx + 5];
                    let total = x.checked_mul(y).and_then(|xy| xy.checked_mul(z));
                    let ok = x > 0
                        && y > 0
                        && z > 0
                        && x <= MAX_WORKGROUP_SIZE_X
                        && y <= MAX_WORKGROUP_SIZE_Y
                        && z <= MAX_WORKGROUP_SIZE_Z
                        && matches!(total, Some(n) if n <= MAX_WORKGROUP_INVOCATIONS);
                    if !ok {
                        return Err(ValidatorError::WorkgroupSizeExceedsLimit {
                            x,
                            y,
                            z,
                            max_invocations: MAX_WORKGROUP_INVOCATIONS,
                        });
                    }
                }
            }
            op::OP_TYPE_INT => {
                // OpTypeInt layout: result_id, width, signedness (4 words).
                if word_count < 4 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let width = words[idx + 2];
                if width == 64 && !opts.allow_shader_i64_f16 {
                    return Err(ValidatorError::ForbiddenScalarType {
                        opcode: op::OP_TYPE_INT,
                        width,
                        why: "64-bit OpTypeInt requires CAPS_SHADER_I64_F16",
                    });
                }
                if (width == 8 || width == 16) && !opts.allow_i8_i16_dot {
                    return Err(ValidatorError::ForbiddenScalarType {
                        opcode: op::OP_TYPE_INT,
                        width,
                        why: "8-bit/16-bit OpTypeInt requires CAPS_SHADER_I8_I16_DOT",
                    });
                }
            }
            op::OP_TYPE_FLOAT => {
                // OpTypeFloat layout: result_id, width, [fp_encoding] (>= 3 words).
                if word_count < 3 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let width = words[idx + 2];
                if width == 16 && !opts.allow_shader_i64_f16 {
                    return Err(ValidatorError::ForbiddenScalarType {
                        opcode: op::OP_TYPE_FLOAT,
                        width,
                        why: "16-bit OpTypeFloat requires CAPS_SHADER_I64_F16",
                    });
                }
            }
            op::OP_TYPE_IMAGE => {
                // OpTypeImage layout: result_id, sampled_type, dim, depth, arrayed, ms, sampled, format, [access].
                if word_count < 9 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let dim = words[idx + 3];
                if dim == rspirv::spirv::Dim::DimSubpassData as u32 && !opts.allow_multiview_subpass {
                    return Err(ValidatorError::ForbiddenCapability {
                        capability: rspirv::spirv::Capability::InputAttachment as u32,
                        why: "SubpassData OpTypeImage requires CAPS_MULTIVIEW_SUBPASS",
                    });
                }
                let ms = words[idx + 6];
                if ms == 1 && !opts.allow_msaa_4x {
                    return Err(ValidatorError::ForbiddenImageMsaa {
                        ms,
                        why: "multisampled OpTypeImage requires CAPS_MSAA_4X",
                    });
                }
                if ms > 1 {
                    return Err(ValidatorError::ForbiddenImageMsaa {
                        ms,
                        why: "unsupported OpTypeImage MS operand > 1",
                    });
                }
            }
            op::OP_TYPE_POINTER => {
                // OpTypePointer layout: result_id, storage_class,
                // pointed_to_type. word_count = 4.
                if word_count < 3 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let sc = words[idx + 2];
                if !opts.allow_bda {
                    for (forbid, why) in storage_classes {
                        if sc == *forbid {
                            return Err(ValidatorError::ForbiddenStorageClass {
                                storage_class: sc, why,
                            });
                        }
                    }
                }
            }
            op::OP_TYPE_FORWARD_POINTER => {
                // OpTypeForwardPointer layout: pointer_type_id, storage_class (3 words).
                if word_count < 3 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let sc = words[idx + 2];
                if !opts.allow_bda {
                    for (forbid, why) in storage_classes {
                        if sc == *forbid {
                            return Err(ValidatorError::ForbiddenStorageClass {
                                storage_class: sc, why,
                            });
                        }
                    }
                }
            }
            op::OP_LOOP_MERGE => {
                loop_count += 1;
                if loop_count > MAX_LOOPS_PER_MODULE {
                    return Err(ValidatorError::TooManyLoops {
                        count: loop_count, cap: MAX_LOOPS_PER_MODULE,
                    });
                }
                // OpLoopMerge layout (SPIR-V §3.32.17):
                //   word 1: merge_block_id
                //   word 2: continue_target_id
                //   word 3: loop_control mask
                //   word 4+: literal operands selected by mask bits,
                //            in the order they're listed in the spec.
                if word_count < 4 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let loop_control_mask = words[idx + 3];

                // STRICT MODE: require MaxIterations (0x020) bit specifically,
                // not just any literal-bearing bit like DependencyLength.
                const MAX_ITERATIONS_BIT: u32 = 0x020;
                if loop_control_mask & MAX_ITERATIONS_BIT == 0 {
                    return Err(ValidatorError::UnboundedLoop { word_offset: idx });
                }

                // For each set bit-with-literal, consume one operand
                // word in mask-bit order. Check that literals don't exceed our cap.
                let mut lit_idx = idx + 4;
                let lit_end = idx + word_count;
                let take_lit = |li: &mut usize| -> Option<u32> {
                    if *li < lit_end {
                        let v = words[*li];
                        *li += 1;
                        Some(v)
                    } else { None }
                };

                let handle_bit = |bit: u32, li: &mut usize|
                    -> Result<(), ValidatorError> {
                    if loop_control_mask & bit != 0 {
                        let lit = take_lit(li).ok_or(
                            ValidatorError::Truncated { word_offset: idx })?;
                        if lit > MAX_LOOP_ITERATIONS {
                            return Err(ValidatorError::LoopIterationsExceedCap {
                                annotated: lit, cap: MAX_LOOP_ITERATIONS,
                            });
                        }
                    }
                    Ok(())
                };
                // Iterate in SPIR-V spec bit order (lowest first).
                handle_bit(0x008, &mut lit_idx)?; // DependencyLength
                handle_bit(0x010, &mut lit_idx)?; // MinIterations
                handle_bit(0x020, &mut lit_idx)?; // MaxIterations
                handle_bit(0x040, &mut lit_idx)?; // IterationMultiple
                handle_bit(0x080, &mut lit_idx)?; // PeelCount
                handle_bit(0x100, &mut lit_idx)?; // PartialCount
            }
            op::OP_FUNCTION => {
                function_count += 1;
                if function_count > MAX_FUNCTIONS_PER_MODULE {
                    return Err(ValidatorError::TooManyFunctions {
                        count: function_count, cap: MAX_FUNCTIONS_PER_MODULE,
                    });
                }
            }
            op::OP_VARIABLE => {
                // OpVariable layout: result_type_id, result_id,
                // storage_class. word_count >= 4.
                if word_count < 4 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let var_id        = words[idx + 2];
                let storage_class = words[idx + 3];
                if resource_storage_class(storage_class) {
                    resource_vars.push((var_id, storage_class));
                }
            }
            op::OP_DECORATE => {
                // OpDecorate layout: target_id, decoration_code, [literals].
                if word_count < 3 {
                    return Err(ValidatorError::Truncated { word_offset: idx });
                }
                let target = words[idx + 1];
                let deco   = words[idx + 2];
                match deco {
                    decoration::DESCRIPTOR_SET => { has_set.insert(target); }
                    decoration::BINDING        => { has_binding.insert(target); }
                    _ => {}
                }
            }
            op::OP_SDOT
            | op::OP_UDOT
            | op::OP_SUDOT
            | op::OP_SDOT_ACC_SAT
            | op::OP_UDOT_ACC_SAT
            | op::OP_SUDOT_ACC_SAT => {
                if !opts.allow_i8_i16_dot {
                    return Err(ValidatorError::ForbiddenInstruction {
                        opcode,
                        why: "integer dot product instructions require CAPS_SHADER_I8_I16_DOT",
                    });
                }
            }
            op::OP_TERMINATE_INVOCATION => {
                if !opts.allow_terminate_invocation {
                    return Err(ValidatorError::ForbiddenInstruction {
                        opcode,
                        why: "OpTerminateInvocation requires CAPS_FULL_GRAPHICS",
                    });
                }
            }
            _ => {}
        }

        idx += word_count;
    }

    // ── Post-pass: entry-point / capability cross-check ──────────
    // Every OpEntryPoint's required Capability must have been
    // declared via an OpCapability somewhere in the module. Kernel
    // model is rejected outright as not part of Atrium's Vulkan-
    // shaped sandbox.
    for model in &entry_models {
        match required_capability_for_model(*model, allow_rt_pipeline) {
            None => {
                return Err(ValidatorError::ForbiddenExecutionModel {
                    execution_model: *model,
                    model_name: execution_model_name(*model),
                });
            }
            Some(required_cap) => {
                if !declared_caps.contains(&required_cap) {
                    return Err(ValidatorError::EntryPointMissingCapability {
                        execution_model: *model,
                        model_name: execution_model_name(*model),
                        required_capability: required_cap,
                    });
                }
            }
        }
    }

    // ── Post-pass: descriptor-binding coverage ────────────────────
    // Every resource OpVariable must carry BOTH DescriptorSet and
    // Binding decorations. SPIR-V allows decorations in any order
    // relative to the variable they target, so this runs after the
    // single forward walk has collected both sides.
    for (var_id, storage_class) in &resource_vars {
        let missing_set     = !has_set.contains(var_id);
        let missing_binding = !has_binding.contains(var_id);
        if missing_set || missing_binding {
            return Err(ValidatorError::UnboundResourceVariable {
                variable_id:    *var_id,
                storage_class:  *storage_class,
                missing_set,
                missing_binding,
            });
        }
    }

    Ok(())
}

/// Decode a SPIR-V literal string: bytes packed into u32 words,
/// little-endian per byte position within a word, NUL-terminated.
fn read_literal_string(words: &[u32]) -> String {
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.push((w & 0xff) as u8);
        bytes.push(((w >> 8) & 0xff) as u8);
        bytes.push(((w >> 16) & 0xff) as u8);
        bytes.push(((w >> 24) & 0xff) as u8);
    }
    let nul = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    bytes.truncate(nul);
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal valid SPIR-V module: just header, no instructions.
    fn minimal_header(version: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(20);
        bytes.extend_from_slice(&SPIRV_MAGIC.to_le_bytes());
        bytes.extend_from_slice(&version.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes()); // generator
        bytes.extend_from_slice(&1u32.to_le_bytes()); // bound
        bytes.extend_from_slice(&0u32.to_le_bytes()); // schema
        bytes
    }

    /// Build header + one OpCapability instruction.
    fn header_with_capability(cap: u32) -> Vec<u8> {
        let mut bytes = minimal_header(0x0001_0000);
        // Word 0: word_count=2 in high 16, opcode=OpCapability(17) in low 16.
        let inst0 = (2u32 << 16) | 17u32;
        bytes.extend_from_slice(&inst0.to_le_bytes());
        bytes.extend_from_slice(&cap.to_le_bytes());
        bytes
    }

    /// Build header + OpExtension with given name.
    fn header_with_extension(name: &str) -> Vec<u8> {
        let mut bytes = minimal_header(0x0001_0000);
        let mut name_bytes = name.as_bytes().to_vec();
        name_bytes.push(0); // NUL
        while name_bytes.len() % 4 != 0 { name_bytes.push(0); }
        let word_count = 1 + name_bytes.len() / 4;
        let inst0 = ((word_count as u32) << 16) | 10u32; // OpExtension = 10
        bytes.extend_from_slice(&inst0.to_le_bytes());
        bytes.extend_from_slice(&name_bytes);
        bytes
    }

    #[test]
    fn accepts_minimal_module() {
        let m = minimal_header(0x0001_0000);
        validate_spirv(&m).expect("minimal SPIR-V header should validate");
    }

    #[test]
    fn rejects_too_short() {
        let m = vec![0u8; 10];
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::TooShort { .. })));
    }

    #[test]
    fn rejects_bad_magic() {
        let mut m = minimal_header(0x0001_0000);
        m[0] ^= 0xFF;
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::BadMagic { .. })));
    }

    #[test]
    fn rejects_unsupported_version() {
        let m = minimal_header(0x0001_FF00); // 1.255 — future
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::UnsupportedVersion { .. })));
    }

    #[test]
    fn rejects_non_word_aligned() {
        let mut m = minimal_header(0x0001_0000);
        m.push(0);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::Truncated { .. })));
    }

    #[test]
    fn rejects_too_long() {
        let mut m = minimal_header(0x0001_0000);
        m.resize(MAX_MODULE_BYTES + 4, 0);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::TooLong { .. })));
    }

    #[test]
    fn accepts_allowed_capability() {
        // Capability 1 = Shader (the basic one).
        let m = header_with_capability(1);
        validate_spirv(&m).expect("Shader capability is allowed");
    }

    #[test]
    fn rejects_buffer_device_address_capability() {
        // 5347 = PhysicalStorageBufferAddresses.
        let m = header_with_capability(5347);
        match validate_spirv(&m) {
            Err(ValidatorError::ForbiddenCapability { capability, .. }) => {
                assert_eq!(capability, 5347);
            }
            other => panic!("expected ForbiddenCapability, got {other:?}"),
        }
    }

    #[test]
    fn rejects_ray_tracing_capability() {
        let m = header_with_capability(4479); // RayTracingKHR
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::ForbiddenCapability { .. })));
    }

    #[test]
    fn rejects_physical_storage_buffer_extension() {
        let m = header_with_extension("SPV_KHR_physical_storage_buffer");
        match validate_spirv(&m) {
            Err(ValidatorError::ForbiddenExtension { name, .. }) => {
                assert_eq!(name, "SPV_KHR_physical_storage_buffer");
            }
            other => panic!("expected ForbiddenExtension, got {other:?}"),
        }
    }

    #[test]
    fn rejects_zero_word_count_instruction() {
        let mut m = minimal_header(0x0001_0000);
        m.extend_from_slice(&0u32.to_le_bytes()); // word0 = 0 ⇒ word_count = 0
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::ZeroWordCount { .. })));
    }

    #[test]
    fn rejects_truncated_instruction() {
        let mut m = minimal_header(0x0001_0000);
        // Claim word_count=4 but only provide 1 word total.
        let inst0 = (4u32 << 16) | 17u32; // OpCapability
        m.extend_from_slice(&inst0.to_le_bytes());
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::Truncated { .. })));
    }

    /// Append one instruction with given opcode and operand words.
    fn push_inst(out: &mut Vec<u8>, opcode: u16, operands: &[u32]) {
        let wc = 1 + operands.len();
        let word0 = ((wc as u32) << 16) | (opcode as u32);
        out.extend_from_slice(&word0.to_le_bytes());
        for o in operands {
            out.extend_from_slice(&o.to_le_bytes());
        }
    }

    #[test]
    fn rejects_physical_storage_buffer_storage_class() {
        // OpTypePointer = 32, operands: result_id, storage_class,
        // pointed_to. storage class 5349 = PhysicalStorageBuffer.
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 32, &[1, 5349, 2]);
        match validate_spirv(&m) {
            Err(ValidatorError::ForbiddenStorageClass { storage_class, .. }) => {
                assert_eq!(storage_class, 5349);
            }
            other => panic!("expected ForbiddenStorageClass, got {other:?}"),
        }
    }

    #[test]
    fn accepts_allowed_storage_class() {
        // 0 = UniformConstant — allowed.
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 32, &[1, 0, 2]);
        validate_spirv(&m).expect("UniformConstant storage class is allowed");
    }

    /// Helper: encode a bounded OpLoopMerge with `MaxIterations`
    /// annotation (bit 0x20 per SPIR-V spec §3.23) and literal
    /// `max` iterations.
    fn bounded_loop_merge(max: u32) -> [u32; 5] {
        [1, 2, 0x20, max, 0]
    }

    #[test]
    fn rejects_too_many_loops() {
        // Build MAX_LOOPS_PER_MODULE + 1 BOUNDED loops, so the loop-
        // count cap fires before the unbounded-loop check.
        let mut m = minimal_header(0x0001_0000);
        let operands = bounded_loop_merge(100);
        for _ in 0..(MAX_LOOPS_PER_MODULE + 1) {
            push_inst(&mut m, 246, &operands);
        }
        match validate_spirv(&m) {
            Err(ValidatorError::TooManyLoops { count, cap }) => {
                assert_eq!(cap, MAX_LOOPS_PER_MODULE);
                assert_eq!(count, MAX_LOOPS_PER_MODULE + 1);
            }
            other => panic!("expected TooManyLoops, got {other:?}"),
        }
    }

    #[test]
    fn accepts_loops_under_cap() {
        let mut m = minimal_header(0x0001_0000);
        let operands = bounded_loop_merge(100);
        for _ in 0..MAX_LOOPS_PER_MODULE {
            push_inst(&mut m, 246, &operands);
        }
        validate_spirv(&m).expect("at-cap bounded loops should validate");
    }

    #[test]
    fn rejects_unroll_alone_in_strict_mode() {
        // STRICT MODE: Unroll without a literal bound is rejected.
        // The toolchain's annotate step adds the literal before this
        // ever reaches the validator. See shader_annotate.rs.
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 246, &[1, 2, 0x01]); // LoopControl = Unroll
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::UnboundedLoop { .. })));
    }

    #[test]
    fn accepts_unroll_paired_with_max_iterations() {
        // Annotated form: Unroll (0x01) preserved (driver unrolls),
        // plus MaxIterations (0x20) literal (validator trusts the bound).
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 246, &[1, 2, 0x01 | 0x20, 256, 0]);
        validate_spirv(&m).expect("Unroll + MaxIterations should validate");
    }

    #[test]
    fn rejects_dont_unroll_alone() {
        // LoopControl = 0x02 (DontUnroll, no literal). Same posture
        // as Unroll-alone: strict mode rejects until annotated.
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 246, &[1, 2, 0x02]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::UnboundedLoop { .. })));
    }

    #[test]
    fn accepts_dont_unroll_paired_with_max_iterations() {
        // 0x02 (DontUnroll) | 0x20 (MaxIterations) + literal.
        // Runtime loop is fine when the compiler also promises a bound.
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 246, &[1, 2, 0x02 | 0x20, 1024, 0]);
        validate_spirv(&m).expect("DontUnroll + MaxIterations should validate");
    }

    #[test]
    fn rejects_unbounded_loop() {
        // OpLoopMerge with loop_control=0 — no MinIterations/MaxIterations.
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 246, &[1, 2, 0]);
        match validate_spirv(&m) {
            Err(ValidatorError::UnboundedLoop { .. }) => {}
            other => panic!("expected UnboundedLoop, got {other:?}"),
        }
    }

    #[test]
    fn accepts_loop_with_min_iterations_annotation() {
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 246, &bounded_loop_merge(1024));
        validate_spirv(&m).expect("loop with MinIterations should validate");
    }

    #[test]
    fn accepts_loop_with_max_iterations_annotation() {
        // 0x20 = MaxIterations per SPIR-V spec §3.23.
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 246, &[1, 2, 0x20, 1024, 0]);
        validate_spirv(&m).expect("loop with MaxIterations should validate");
    }

    #[test]
    fn rejects_loop_iterations_above_cap() {
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 246, &bounded_loop_merge(MAX_LOOP_ITERATIONS + 1));
        match validate_spirv(&m) {
            Err(ValidatorError::LoopIterationsExceedCap { annotated, cap }) => {
                assert_eq!(annotated, MAX_LOOP_ITERATIONS + 1);
                assert_eq!(cap, MAX_LOOP_ITERATIONS);
            }
            other => panic!("expected LoopIterationsExceedCap, got {other:?}"),
        }
    }

    #[test]
    fn handles_multiple_loop_control_literals_in_order() {
        // Set DependencyLength (0x008) + MinIterations (0x010) + MaxIterations (0x020),
        // all with literals. Validator must consume them in spec-bit order.
        let mut m = minimal_header(0x0001_0000);
        // operands: merge, continue, mask, dep_len_lit, min_iter_lit, max_iter_lit
        push_inst(&mut m, 246, &[1, 2, 0x008 | 0x010 | 0x020, 4, 256, 1024]);
        validate_spirv(&m).expect("ordered loop-control literals should parse");
    }

    #[test]
    fn rejects_loop_without_max_iterations_despite_other_literals() {
        // DependencyLength (0x008) or MinIterations (0x010) without MaxIterations (0x020)
        // must be rejected as UnboundedLoop.
        for mask in [0x008u32, 0x010u32, 0x008 | 0x010] {
            let mut m = minimal_header(0x0001_0000);
            push_inst(&mut m, 246, &[1, 2, mask, 4, 256]);
            assert!(
                matches!(validate_spirv(&m), Err(ValidatorError::UnboundedLoop { .. })),
                "mask {mask:#x} without MaxIterations must fail"
            );
        }
    }

    #[test]
    fn rejects_truncated_inspected_instructions() {
        // OP_CAPABILITY < 2
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_CAPABILITY, &[]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::Truncated { .. })));

        // OP_ENTRY_POINT < 3
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_ENTRY_POINT, &[5]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::Truncated { .. })));

        // OP_TYPE_POINTER < 3
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_TYPE_POINTER, &[1]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::Truncated { .. })));

        // OP_TYPE_FORWARD_POINTER < 3
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_TYPE_FORWARD_POINTER, &[1]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::Truncated { .. })));

        // OP_VARIABLE < 4
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_VARIABLE, &[1, 2]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::Truncated { .. })));

        // OP_DECORATE < 3
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_DECORATE, &[1]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::Truncated { .. })));

        // OP_MEMORY_MODEL < 3
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_MEMORY_MODEL, &[0]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::Truncated { .. })));
    }

    #[test]
    fn rejects_forbidden_capabilities_and_extensions_and_non_allowlisted() {
        let m = header_with_extension("SPV_EXT_descriptor_indexing");
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::ForbiddenExtension { .. })));

        for cap in [
            5300u32, // DescriptorIndexing
            5302,    // RuntimeDescriptorArray
            11,      // Addresses
            38,      // GenericPointer
            5341,    // RayTracingMotionBlurNV
            5336,    // RayTracingPositionFetchKHR
            rspirv::spirv::Capability::RayQueryKHR as u32, // RayQueryKHR (gated on allow_ray_query)
            4477,    // legacy 4477
            9999,    // unknown non-allowlisted capability
        ] {
            let m = header_with_capability(cap);
            assert!(
                matches!(validate_spirv(&m), Err(ValidatorError::ForbiddenCapability { capability, .. }) if capability == cap),
                "capability {cap} must be rejected under default options"
            );
        }

        // RayQueryKHR passes when allow_ray_query is enabled.
        let m = header_with_capability(rspirv::spirv::Capability::RayQueryKHR as u32);
        validate_spirv_with_options(&m, &ValidatorOptions { allow_ray_query: true, ..Default::default() })
            .expect("RayQueryKHR allowed when allow_ray_query is true");

        // Wave 5B texture / query capabilities pass under default options.
        for cap in [
            rspirv::spirv::Capability::ImageQuery as u32,
            rspirv::spirv::Capability::Sampled1D as u32,
            rspirv::spirv::Capability::Image1D as u32,
            rspirv::spirv::Capability::SampledCubeArray as u32,
            rspirv::spirv::Capability::ImageCubeArray as u32,
            rspirv::spirv::Capability::StorageImageReadWithoutFormat as u32,
            rspirv::spirv::Capability::StorageImageWriteWithoutFormat as u32,
            rspirv::spirv::Capability::StorageImageExtendedFormats as u32,
        ] {
            let m = header_with_capability(cap);
            validate_spirv(&m).unwrap_or_else(|e| panic!("capability {cap} should pass: {e:?}"));
        }

        // Wave 20A VulkanMemoryModel + VulkanMemoryModelDeviceScope pass with Logical/Vulkan memory model.
        let mut vmm = minimal_header(0x0001_0500);
        push_inst(&mut vmm, op::OP_CAPABILITY, &[rspirv::spirv::Capability::Shader as u32]);
        push_inst(&mut vmm, op::OP_CAPABILITY, &[rspirv::spirv::Capability::VulkanMemoryModel as u32]);
        push_inst(
            &mut vmm,
            op::OP_CAPABILITY,
            &[rspirv::spirv::Capability::VulkanMemoryModelDeviceScope as u32],
        );
        push_inst(
            &mut vmm,
            op::OP_MEMORY_MODEL,
            &[
                rspirv::spirv::AddressingModel::Logical as u32,
                rspirv::spirv::MemoryModel::Vulkan as u32,
            ],
        );
        validate_spirv(&vmm).expect("VulkanMemoryModel + VulkanMemoryModelDeviceScope should pass");
    }

    #[test]
    fn rejects_memory_model_and_forward_pointer_bda_when_disallowed() {
        // OpMemoryModel Physical64 (2) / GLSL450 (1)
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_MEMORY_MODEL, &[2, 1]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::ForbiddenMemoryModel { .. })));

        // OpMemoryModel PhysicalStorageBuffer64 (5348) / Vulkan (3)
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_MEMORY_MODEL, &[5348, 3]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::ForbiddenMemoryModel { .. })));
        validate_spirv_with_options(&m, &ValidatorOptions { allow_bda: true, ..Default::default() })
            .expect("PhysicalStorageBuffer64 allowed when allow_bda is true");

        // OpTypeForwardPointer %1 PhysicalStorageBuffer (5349)
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_TYPE_FORWARD_POINTER, &[1, 5349]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::ForbiddenStorageClass { storage_class: 5349, .. })));
        validate_spirv_with_options(&m, &ValidatorOptions { allow_bda: true, ..Default::default() })
            .expect("ForwardPointer PhysicalStorageBuffer allowed when allow_bda is true");
    }

    #[test]
    fn enforces_workgroup_local_size_bounds() {
        // Valid 8x8x1 = 64
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_EXECUTION_MODE, &[1, 17, 8, 8, 1]);
        validate_spirv(&m).expect("8x8x1 LocalSize should pass");

        // Zero dimension
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_EXECUTION_MODE, &[1, 17, 0, 1, 1]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::WorkgroupSizeExceedsLimit { .. })));

        // Overflowing / exceeding 1024 total invocations
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_EXECUTION_MODE, &[1, 17, 32, 32, 2]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::WorkgroupSizeExceedsLimit { .. })));

        // Z > 64
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, op::OP_EXECUTION_MODE, &[1, 17, 1, 1, 65]);
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::WorkgroupSizeExceedsLimit { .. })));
    }

    #[test]
    fn rejects_too_many_functions() {
        // OpFunction = 54. Build MAX_FUNCTIONS_PER_MODULE + 1 of them.
        let mut m = minimal_header(0x0001_0000);
        for _ in 0..(MAX_FUNCTIONS_PER_MODULE + 1) {
            // OpFunction: result_type, result_id, function_control,
            // function_type. word_count = 5.
            push_inst(&mut m, 54, &[1, 2, 0, 3]);
        }
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::TooManyFunctions { .. })));
    }

    #[test]
    fn rejects_too_many_instructions() {
        // OpNop = 0 (one-word instruction). Build > cap.
        let mut m = minimal_header(0x0001_0000);
        for _ in 0..(MAX_INSTRUCTIONS_PER_MODULE + 1) {
            push_inst(&mut m, 0, &[]);
        }
        assert!(matches!(validate_spirv(&m), Err(ValidatorError::TooManyInstructions { .. })));
    }

    /// Real slangc 2026.8 output. Captured corpus: compute kernel
    /// with `[unroll(8)] for (uint i = 0; i < 8; ++i)`. The
    /// resulting OpLoopMerge carries `LoopControl = Unroll (0x01)`.
    /// Pinning this in source means CI catches it if a future
    /// validator change accidentally regresses the slangc path.
    const SLANGC_UNROLL_LOOP_SPV: &[u32] = &[
        0x07230203, 0x00010300, 0x00280000, 0x00000035, 0x00000000, 0x00020011, 0x00000001, 0x0003000e,
        0x00000000, 0x00000001, 0x0006000f, 0x00000005, 0x00000002, 0x6e69616d, 0x00000000, 0x0000002a,
        0x00060010, 0x00000002, 0x00000011, 0x00000001, 0x00000001, 0x00000001, 0x00030003, 0x0000000b,
        0x00000001, 0x00030005, 0x00000007, 0x00000069, 0x00030005, 0x00000007, 0x00000069, 0x00030005,
        0x00000008, 0x006d7573, 0x00030005, 0x00000008, 0x006d7573, 0x00030005, 0x0000001d, 0x006d7573,
        0x00030005, 0x00000021, 0x00000069, 0x00070005, 0x00000030, 0x74535752, 0x74637572, 0x64657275,
        0x66667542, 0x00007265, 0x00060006, 0x00000030, 0x00000000, 0x656d5f5f, 0x7265626d, 0x00000030,
        0x00040005, 0x00000033, 0x5f74756f, 0x00667562, 0x00040005, 0x00000002, 0x6e69616d, 0x00000000,
        0x00040047, 0x0000002a, 0x0000000b, 0x0000001c, 0x00040047, 0x00000031, 0x00000006, 0x00000004,
        0x00030047, 0x00000030, 0x00000003, 0x00050048, 0x00000030, 0x00000000, 0x00000023, 0x00000000,
        0x00040047, 0x00000033, 0x00000021, 0x00000000, 0x00040047, 0x00000033, 0x00000022, 0x00000000,
        0x00020013, 0x00000001, 0x00030021, 0x00000003, 0x00000001, 0x00040015, 0x00000005, 0x00000020,
        0x00000000, 0x00040020, 0x00000006, 0x00000007, 0x00000005, 0x0004002b, 0x00000005, 0x00000013,
        0x00000000, 0x00020014, 0x00000017, 0x0004002b, 0x00000005, 0x00000019, 0x00000008, 0x0004002b,
        0x00000005, 0x00000022, 0x00000001, 0x00040017, 0x00000027, 0x00000005, 0x00000003, 0x00040020,
        0x00000029, 0x00000001, 0x00000027, 0x00040015, 0x0000002c, 0x00000020, 0x00000001, 0x0004002b,
        0x0000002c, 0x0000002d, 0x00000000, 0x00040020, 0x0000002e, 0x00000002, 0x00000005, 0x0003001d,
        0x00000031, 0x00000005, 0x0003001e, 0x00000030, 0x00000031, 0x00040020, 0x00000032, 0x00000002,
        0x00000030, 0x0004003b, 0x00000029, 0x0000002a, 0x00000001, 0x0004003b, 0x00000032, 0x00000033,
        0x00000002, 0x00050036, 0x00000001, 0x00000002, 0x00000000, 0x00000003, 0x000200f8, 0x00000004,
        0x0004003b, 0x00000006, 0x00000007, 0x00000007, 0x0004003b, 0x00000006, 0x00000008, 0x00000007,
        0x0003003e, 0x00000007, 0x00000013, 0x0003003e, 0x00000008, 0x00000013, 0x000200f9, 0x00000009,
        0x000200f8, 0x00000009, 0x000400f6, 0x00000012, 0x00000010, 0x00000001, 0x000200f9, 0x0000000a,
        0x000200f8, 0x0000000a, 0x000200f9, 0x0000000b, 0x000200f8, 0x0000000b, 0x000200f9, 0x0000000c,
        0x000200f8, 0x0000000c, 0x0004003d, 0x00000005, 0x00000016, 0x00000007, 0x000500b0, 0x00000017,
        0x00000018, 0x00000016, 0x00000019, 0x000300f7, 0x0000000d, 0x00000000, 0x000400fa, 0x00000018,
        0x0000000d, 0x00000011, 0x000200f8, 0x00000011, 0x000200f9, 0x00000012, 0x000200f8, 0x0000000d,
        0x0004003d, 0x00000005, 0x0000001b, 0x00000007, 0x0004003d, 0x00000005, 0x0000001c, 0x00000008,
        0x00050080, 0x00000005, 0x0000001d, 0x0000001c, 0x0000001b, 0x000200f9, 0x0000000e, 0x000200f8,
        0x0000000e, 0x000200f9, 0x0000000f, 0x000200f8, 0x0000000f, 0x0004003d, 0x00000005, 0x00000020,
        0x00000007, 0x00050080, 0x00000005, 0x00000021, 0x00000020, 0x00000022, 0x0003003e, 0x00000007,
        0x00000021, 0x0003003e, 0x00000008, 0x0000001d, 0x000200f9, 0x00000010, 0x000200f8, 0x00000010,
        0x000200f9, 0x00000009, 0x000200f8, 0x00000012, 0x0004003d, 0x00000027, 0x00000028, 0x0000002a,
        0x00050051, 0x00000005, 0x0000002b, 0x00000028, 0x00000000, 0x00060041, 0x0000002e, 0x0000002f,
        0x00000033, 0x0000002d, 0x0000002b, 0x0004003d, 0x00000005, 0x00000034, 0x00000008, 0x0003003e,
        0x0000002f, 0x00000034, 0x000100fd, 0x00010038,
    ];

    #[test]
    fn rejects_raw_slangc_output_in_strict_mode() {
        // Real slangc 2026.8 emits LoopControl = Unroll (0x01) with
        // no literal. Strict mode rejects this. The toolchain's
        // annotate step (shader_annotate.rs) is responsible for
        // injecting MaxIterations before the bytes reach the
        // validator. CI pins this so any future relaxation is a
        // deliberate, reviewed change.
        let mut bytes = Vec::with_capacity(SLANGC_UNROLL_LOOP_SPV.len() * 4);
        for w in SLANGC_UNROLL_LOOP_SPV {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        assert_eq!(bytes.len(), 1136, "fixture should match captured slangc output");
        assert!(matches!(validate_spirv(&bytes),
                         Err(ValidatorError::UnboundedLoop { .. })),
                "strict mode must reject raw slangc Unroll-only output");
    }

    /// Build header + an OpVariable for a resource storage class
    /// with a result-id, optionally followed by Decorate instructions
    /// targeting it. Supplies `result_type=99` since we don't model
    /// the type-pointer chain.
    fn resource_variable_module(
        storage_class: u32,
        decorate_set: bool,
        decorate_binding: bool,
    ) -> Vec<u8> {
        let mut m = minimal_header(0x0001_0000);
        // OpVariable: result_type=99, result_id=42, storage_class.
        push_inst(&mut m, 59, &[99, 42, storage_class]);
        if decorate_set {
            // OpDecorate target=42 DescriptorSet=34 literal=0
            push_inst(&mut m, 71, &[42, 34, 0]);
        }
        if decorate_binding {
            // OpDecorate target=42 Binding=33 literal=0
            push_inst(&mut m, 71, &[42, 33, 0]);
        }
        m
    }

    #[test]
    fn rejects_uniform_variable_missing_descriptor_set() {
        // storage_class=2 Uniform, only Binding decorated.
        let m = resource_variable_module(2, false, true);
        match validate_spirv(&m) {
            Err(ValidatorError::UnboundResourceVariable {
                variable_id, storage_class, missing_set, missing_binding,
            }) => {
                assert_eq!(variable_id, 42);
                assert_eq!(storage_class, 2);
                assert!(missing_set);
                assert!(!missing_binding);
            }
            other => panic!("expected UnboundResourceVariable, got {other:?}"),
        }
    }

    #[test]
    fn rejects_storage_buffer_missing_binding() {
        // storage_class=12 StorageBuffer, only DescriptorSet decorated.
        let m = resource_variable_module(12, true, false);
        match validate_spirv(&m) {
            Err(ValidatorError::UnboundResourceVariable {
                missing_set, missing_binding, ..
            }) => {
                assert!(!missing_set);
                assert!(missing_binding);
            }
            other => panic!("expected UnboundResourceVariable, got {other:?}"),
        }
    }

    #[test]
    fn rejects_uniform_constant_missing_both_decorations() {
        // storage_class=0 UniformConstant, neither decoration.
        let m = resource_variable_module(0, false, false);
        match validate_spirv(&m) {
            Err(ValidatorError::UnboundResourceVariable {
                missing_set, missing_binding, ..
            }) => {
                assert!(missing_set);
                assert!(missing_binding);
            }
            other => panic!("expected UnboundResourceVariable, got {other:?}"),
        }
    }

    #[test]
    fn accepts_resource_variable_with_both_decorations() {
        for sc in [0u32, 2, 10, 11, 12] {
            let m = resource_variable_module(sc, true, true);
            validate_spirv(&m).unwrap_or_else(|e| panic!(
                "storage_class {sc} with both decorations should validate; got {e}"
            ));
        }
    }

    #[test]
    fn accepts_non_resource_variable_without_decorations() {
        // storage_class=7 Function — local variable, not a resource.
        // No decorations required.
        let m = resource_variable_module(7, false, false);
        validate_spirv(&m).expect("Function-class variable doesn't need decorations");

        // storage_class=9 PushConstant — accessed via pipeline layout,
        // not a descriptor. No decorations required either.
        let m = resource_variable_module(9, false, false);
        validate_spirv(&m).expect("PushConstant doesn't need DescriptorSet/Binding");
    }

    #[test]
    fn decorations_can_precede_variable() {
        // Real-world SPIR-V often emits all OpDecorate instructions
        // before the OpVariable they target. Test the two-pass logic.
        let mut m = minimal_header(0x0001_0000);
        // Decorations first.
        push_inst(&mut m, 71, &[42, 34, 0]); // DescriptorSet
        push_inst(&mut m, 71, &[42, 33, 0]); // Binding
        // OpVariable last.
        push_inst(&mut m, 59, &[99, 42, 12]); // StorageBuffer
        validate_spirv(&m).expect("decoration-before-variable order should validate");
    }

    /// Helper: build a module with an OpEntryPoint and optionally
    /// preceding OpCapability declarations. `name` becomes the
    /// entry-point name (length must be ≤ 4 to fit in one extra word).
    fn module_with_entry_point(
        capabilities: &[u32],
        execution_model: u32,
        name: &str,
    ) -> Vec<u8> {
        let mut m = minimal_header(0x0001_0000);
        for cap in capabilities {
            push_inst(&mut m, 17, &[*cap]);  // OpCapability
        }
        // OpEntryPoint: execution_model, function_id=99, name words.
        // SPIR-V literal string: NUL-terminated, packed LE into u32 words.
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(0);
        while bytes.len() % 4 != 0 { bytes.push(0); }
        let n_words = bytes.len() / 4;
        let mut name_words = Vec::new();
        for chunk in bytes.chunks_exact(4) {
            name_words.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        let mut operands = vec![execution_model, 99];
        operands.extend_from_slice(&name_words);
        let _ = n_words;
        push_inst(&mut m, 15, &operands); // OpEntryPoint
        m
    }

    #[test]
    fn rejects_vertex_entry_point_without_shader_capability() {
        // No capabilities declared, but a Vertex entry point.
        let m = module_with_entry_point(&[], 0, "main");
        match validate_spirv(&m) {
            Err(ValidatorError::EntryPointMissingCapability {
                execution_model, required_capability, ..
            }) => {
                assert_eq!(execution_model, 0);
                assert_eq!(required_capability, 1); // Shader
            }
            other => panic!("expected EntryPointMissingCapability, got {other:?}"),
        }
    }

    #[test]
    fn rejects_geometry_entry_point_without_geometry_capability() {
        // Only Shader (1) declared, but a Geometry (3) entry point.
        let m = module_with_entry_point(&[1], 3, "main");
        match validate_spirv(&m) {
            Err(ValidatorError::EntryPointMissingCapability {
                execution_model, required_capability, ..
            }) => {
                assert_eq!(execution_model, 3);
                assert_eq!(required_capability, 2); // Geometry
            }
            other => panic!("expected EntryPointMissingCapability, got {other:?}"),
        }
    }

    #[test]
    fn accepts_compute_entry_point_with_shader_capability() {
        // GLCompute (5) needs Shader (1).
        let m = module_with_entry_point(&[1], 5, "main");
        validate_spirv(&m).expect("GLCompute + Shader cap should validate");
    }

    #[test]
    fn rejects_kernel_execution_model() {
        // Kernel mode (6) is forbidden by Atrium's sandbox policy.
        // The forbidden-cap denylist also catches Kernel capability
        // independently, but Kernel model can be declared without
        // the cap (which is illegal SPIR-V anyway). We reject the
        // model at the cross-check post-pass.
        //
        // Note: declaring Kernel cap (6) would be caught by the
        // forbidden-capability check FIRST. So this test uses
        // Shader (1) cap with Kernel (6) model to exercise the
        // execution-model-only path.
        let m = module_with_entry_point(&[1], 6, "main");
        match validate_spirv(&m) {
            Err(ValidatorError::ForbiddenExecutionModel { execution_model, .. }) => {
                assert_eq!(execution_model, 6);
            }
            other => panic!("expected ForbiddenExecutionModel, got {other:?}"),
        }
    }

    #[test]
    fn rejects_kernel_capability_directly() {
        // Kernel (6) capability is on the forbidden-cap denylist.
        // This fires BEFORE the entry-point post-pass so the error
        // variant is ForbiddenCapability, not ForbiddenExecutionModel.
        let mut m = minimal_header(0x0001_0000);
        push_inst(&mut m, 17, &[6]); // OpCapability Kernel
        match validate_spirv(&m) {
            Err(ValidatorError::ForbiddenCapability { capability: 6, .. }) => {}
            other => panic!("expected ForbiddenCapability(6), got {other:?}"),
        }
    }

    #[test]
    fn accepts_module_with_no_entry_point() {
        // Library shaders / shader fragments may have no entry point;
        // they'd be linked into a real module before validation.
        // The cross-check only applies when an entry point exists.
        let m = minimal_header(0x0001_0000);
        validate_spirv(&m).expect("module with no entry point should validate");
    }

    #[test]
    fn validates_annotated_slangc_output() {
        // Round-trip: raw slangc → annotate → validate. This is the
        // pipeline atrium-pkg's install hook and bundles/*/build.sh
        // run. Proves the toolchain composition is sound.
        let mut bytes = Vec::with_capacity(SLANGC_UNROLL_LOOP_SPV.len() * 4);
        for w in SLANGC_UNROLL_LOOP_SPV {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        let report = crate::shader_annotate::annotate_loop_merges(&bytes, 65536)
            .expect("annotate should accept real slangc output");
        assert_eq!(report.patched, 1, "real corpus has one OpLoopMerge");
        validate_spirv(&report.bytes).expect(
            "annotated slangc output should pass strict-mode validator"
        );
    }

    #[test]
    fn fuzz_random_bytes_never_panics() {
        // Quick fuzz: 1000 random byte buffers of varying lengths.
        // Validator must reject all (or accidentally accept if the
        // bytes happen to form a valid module), but never panic.
        for seed in 0..1000u64 {
            let mut bytes = Vec::with_capacity(256);
            let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15);
            let n = (x as usize) % 256;
            for _ in 0..n {
                x = x.wrapping_mul(0x9E3779B97F4A7C15).wrapping_add(1);
                bytes.push((x >> 56) as u8);
            }
            let _ = validate_spirv(&bytes); // must not panic
        }
    }

    /// Phase 2.4 — long-tail validator cross-check against upstream
    /// SPIRV-Tools. Gated behind the `spirv-tools-cross-check` cargo
    /// feature so default `cargo test` doesn't require libSPIRV-Tools.
    ///
    /// Run with:
    ///   cargo test --features spirv-tools-cross-check
    ///
    /// The contract we're enforcing: SPIR-V the hand validator
    /// ACCEPTS must also be accepted by upstream SPIRV-Tools. If
    /// spirv-tools rejects something we accept, it's a real bug —
    /// either our test fixture is malformed or our validator is
    /// missing a structural check.
    ///
    /// We don't test the inverse direction (things we reject that
    /// spirv-tools accepts): our rules are stricter on purpose
    /// (forbidden capabilities, bounded loops, etc.), and we expect
    /// spirv-tools to accept what we deliberately ban.
    #[test]
    fn allows_rt_pipeline_when_enabled() {
        let mut m = minimal_header(0x0001_0500);
        push_inst(&mut m, 17, &[4479]); // OpCapability RayTracingKHR
        push_inst(&mut m, 15, &[5313, 1, 0x6e69_616d, 0]); // OpEntryPoint RayGenerationKHR %1 "main"
        assert!(validate_spirv(&m).is_err());
        validate_spirv_with_rt_pipeline(&m, true).expect("RT pipeline allowed when capability set");
    }

    #[test]
    fn gates_i64_f16_and_msaa_image_when_negotiated() {
        use rspirv::spirv::Capability as C;
        for cap in [
            C::Int64 as u32,
            C::Int64Atomics as u32,
            C::Float16 as u32,
            C::StorageBuffer16BitAccess as u32,
        ] {
            let m = header_with_capability(cap);
            assert!(
                matches!(validate_spirv(&m), Err(ValidatorError::ForbiddenCapability { capability, .. }) if capability == cap),
                "capability {cap} must be rejected without allow_shader_i64_f16"
            );
            validate_spirv_with_options(
                &m,
                &ValidatorOptions { allow_shader_i64_f16: true, ..Default::default() },
            )
            .expect("i64/f16 capability allowed when allow_shader_i64_f16 is true");
        }

        // OpTypeInt(64) / OpTypeFloat(16) without OpCapability Int64 / Float16
        // must still be rejected unless allow_shader_i64_f16 is enabled.
        let mut m_i64 = minimal_header(0x0001_0300);
        push_inst(&mut m_i64, op::OP_TYPE_INT, &[2, 64, 0]);
        assert!(matches!(
            validate_spirv_with_options(&m_i64, &ValidatorOptions::default()),
            Err(ValidatorError::ForbiddenScalarType { opcode: 21, width: 64, .. })
        ));
        validate_spirv_with_options(
            &m_i64,
            &ValidatorOptions { allow_shader_i64_f16: true, ..Default::default() },
        )
        .expect("OpTypeInt(64) allowed when allow_shader_i64_f16 is true");

        let mut m_f16 = minimal_header(0x0001_0300);
        push_inst(&mut m_f16, op::OP_TYPE_FLOAT, &[2, 16]);
        assert!(matches!(
            validate_spirv_with_options(&m_f16, &ValidatorOptions::default()),
            Err(ValidatorError::ForbiddenScalarType { opcode: 22, width: 16, .. })
        ));
        validate_spirv_with_options(
            &m_f16,
            &ValidatorOptions { allow_shader_i64_f16: true, ..Default::default() },
        )
        .expect("OpTypeFloat(16) allowed when allow_shader_i64_f16 is true");

        // OpTypeImage with MS=1 (Dim2D=1, depth=0, arrayed=0, ms=1, sampled=1, format=0)
        let mut m_ms = minimal_header(0x0001_0300);
        push_inst(&mut m_ms, op::OP_TYPE_IMAGE, &[2, 1, 1, 0, 0, 1, 1, 0]);
        assert!(matches!(
            validate_spirv(&m_ms),
            Err(ValidatorError::ForbiddenImageMsaa { ms: 1, .. })
        ));
        validate_spirv_with_options(
            &m_ms,
            &ValidatorOptions { allow_msaa_4x: true, ..Default::default() },
        )
        .expect("MS=1 OpTypeImage allowed when allow_msaa_4x is true");

        // OpTypeImage with MS=2 always rejected
        let mut m_ms2 = minimal_header(0x0001_0300);
        push_inst(&mut m_ms2, op::OP_TYPE_IMAGE, &[2, 1, 1, 0, 0, 2, 1, 0]);
        assert!(matches!(
            validate_spirv_with_options(
                &m_ms2,
                &ValidatorOptions { allow_msaa_4x: true, ..Default::default() },
            ),
            Err(ValidatorError::ForbiddenImageMsaa { ms: 2, .. })
        ));
    }

    #[test]
    fn wave8_i8_i16_dot_and_terminate_invocation_capability_gating() {
        use rspirv::spirv::Capability as C;
        let push_inst = |buf: &mut Vec<u8>, opcode: u16, operands: &[u32]| {
            let wc = 1 + operands.len();
            let head = ((wc as u32) << 16) | u32::from(opcode);
            buf.extend_from_slice(&head.to_le_bytes());
            for &opw in operands {
                buf.extend_from_slice(&opw.to_le_bytes());
            }
        };

        for cap in [
            C::Int8 as u32,
            C::Int16 as u32,
            C::StorageBuffer8BitAccess as u32,
            C::UniformAndStorageBuffer8BitAccess as u32,
            C::UniformAndStorageBuffer16BitAccess as u32,
            C::DotProduct as u32,
            C::DotProductInputAll as u32,
            C::DotProductInput4x8Bit as u32,
            C::DotProductInput4x8BitPacked as u32,
        ] {
            let m = header_with_capability(cap);
            assert!(
                matches!(validate_spirv(&m), Err(ValidatorError::ForbiddenCapability { capability, .. }) if capability == cap),
                "capability {cap} must be rejected without allow_i8_i16_dot"
            );
            validate_spirv_with_options(
                &m,
                &ValidatorOptions { allow_i8_i16_dot: true, ..Default::default() },
            )
            .expect("i8/i16/dot capability allowed when allow_i8_i16_dot is true");
        }

        // OpTypeInt(8) / OpTypeInt(16) without OpCapability must fail closed when !allow_i8_i16_dot.
        for width in [8u32, 16u32] {
            let mut m = minimal_header(0x0001_0500);
            push_inst(&mut m, op::OP_TYPE_INT, &[2, width, 0]);
            assert!(matches!(
                validate_spirv(&m),
                Err(ValidatorError::ForbiddenScalarType { opcode: 21, width: w, .. }) if w == width
            ));
            validate_spirv_with_options(
                &m,
                &ValidatorOptions { allow_i8_i16_dot: true, ..Default::default() },
            )
            .expect("OpTypeInt(8/16) allowed when allow_i8_i16_dot is true");
        }

        // Op{S,U,SU}Dot{,AccSat} fail closed when !allow_i8_i16_dot.
        for dot_op in [
            op::OP_SDOT,
            op::OP_UDOT,
            op::OP_SUDOT,
            op::OP_SDOT_ACC_SAT,
            op::OP_UDOT_ACC_SAT,
            op::OP_SUDOT_ACC_SAT,
        ] {
            let mut m = minimal_header(0x0001_0600);
            push_inst(&mut m, dot_op, &[1, 2, 3, 4]);
            assert!(matches!(
                validate_spirv(&m),
                Err(ValidatorError::ForbiddenInstruction { opcode, .. }) if opcode == dot_op
            ));
            validate_spirv_with_options(
                &m,
                &ValidatorOptions { allow_i8_i16_dot: true, ..Default::default() },
            )
            .expect("dot product op allowed when allow_i8_i16_dot is true");
        }

        // Extensions gated on allow_i8_i16_dot / allow_terminate_invocation.
        for ext in [
            "SPV_KHR_8bit_storage",
            "SPV_KHR_16bit_storage",
            "SPV_KHR_integer_dot_product",
        ] {
            let m = header_with_extension(ext);
            assert!(matches!(validate_spirv(&m), Err(ValidatorError::ForbiddenExtension { .. })));
            validate_spirv_with_options(
                &m,
                &ValidatorOptions { allow_i8_i16_dot: true, ..Default::default() },
            )
            .unwrap();
        }
        // StorageBuffer16BitAccess capability must be allowed under allow_i8_i16_dot
        // even when allow_shader_i64_f16 is false.
        let mut m_16bit = minimal_header(0x0001_0300);
        push_inst(&mut m_16bit, op::OP_CAPABILITY, &[rspirv::spirv::Capability::StorageBuffer16BitAccess as u32]);
        assert!(matches!(
            validate_spirv(&m_16bit),
            Err(ValidatorError::ForbiddenCapability { .. })
        ));
        validate_spirv_with_options(
            &m_16bit,
            &ValidatorOptions {
                allow_i8_i16_dot: true,
                allow_shader_i64_f16: false,
                ..Default::default()
            },
        )
        .expect("StorageBuffer16BitAccess allowed when allow_i8_i16_dot is true");
        let m_term_ext = header_with_extension("SPV_KHR_terminate_invocation");
        assert!(matches!(validate_spirv(&m_term_ext), Err(ValidatorError::ForbiddenExtension { .. })));
        validate_spirv_with_options(
            &m_term_ext,
            &ValidatorOptions { allow_terminate_invocation: true, ..Default::default() },
        )
        .unwrap();

        let mut m_term_op = minimal_header(0x0001_0600);
        push_inst(&mut m_term_op, op::OP_TERMINATE_INVOCATION, &[]);
        assert!(matches!(
            validate_spirv(&m_term_op),
            Err(ValidatorError::ForbiddenInstruction { opcode, .. }) if opcode == op::OP_TERMINATE_INVOCATION
        ));
        validate_spirv_with_options(
            &m_term_op,
            &ValidatorOptions { allow_terminate_invocation: true, ..Default::default() },
        )
        .unwrap();

        for (cap, name) in [
            (rspirv::spirv::Capability::MultiView as u32, "MultiView"),
            (rspirv::spirv::Capability::InputAttachment as u32, "InputAttachment"),
        ] {
            let mut m_mv = minimal_header(0x0001_0300);
            push_inst(&mut m_mv, op::OP_CAPABILITY, &[cap]);
            assert!(
                matches!(validate_spirv(&m_mv), Err(ValidatorError::ForbiddenCapability { .. })),
                "{name} must be rejected without allow_multiview_subpass"
            );
            validate_spirv_with_options(
                &m_mv,
                &ValidatorOptions { allow_multiview_subpass: true, ..Default::default() },
            )
            .unwrap_or_else(|e| panic!("{name} allowed with allow_multiview_subpass: {e}"));
        }
        let mut m_subpass_img = minimal_header(0x0001_0300);
        // OpTypeVoid %1, OpTypeImage %2 = %1 DimSubpassData(6) 0 0 0 2 Unknown
        push_inst(&mut m_subpass_img, op::OP_TYPE_FLOAT, &[1, 32]);
        push_inst(&mut m_subpass_img, op::OP_TYPE_IMAGE, &[2, 1, 6, 0, 0, 0, 2, 0]);
        assert!(matches!(
            validate_spirv(&m_subpass_img),
            Err(ValidatorError::ForbiddenCapability { .. })
        ));
        validate_spirv_with_options(
            &m_subpass_img,
            &ValidatorOptions { allow_multiview_subpass: true, ..Default::default() },
        )
        .expect("SubpassData OpTypeImage allowed with allow_multiview_subpass");

        for cap in [
            rspirv::spirv::Capability::SampledBuffer as u32,
            rspirv::spirv::Capability::ImageBuffer as u32,
        ] {
            let mut m_tb = minimal_header(0x0001_0300);
            push_inst(&mut m_tb, op::OP_CAPABILITY, &[cap]);
            validate_spirv(&m_tb).expect("SampledBuffer / ImageBuffer must be allowed");
        }
        for cap in [
            rspirv::spirv::Capability::UniformTexelBufferArrayDynamicIndexing as u32,
            rspirv::spirv::Capability::StorageTexelBufferArrayDynamicIndexing as u32,
            rspirv::spirv::Capability::UniformTexelBufferArrayNonUniformIndexing as u32,
            rspirv::spirv::Capability::StorageTexelBufferArrayNonUniformIndexing as u32,
        ] {
            let mut m_tb_idx = minimal_header(0x0001_0500);
            push_inst(&mut m_tb_idx, op::OP_CAPABILITY, &[cap]);
            assert!(matches!(
                validate_spirv(&m_tb_idx),
                Err(ValidatorError::ForbiddenCapability { .. })
            ));
            validate_spirv_with_options(
                &m_tb_idx,
                &ValidatorOptions { allow_descriptor_indexing: true, ..Default::default() },
            )
            .expect("texel buffer indexing capabilities allowed when allow_descriptor_indexing=true");
        }

        // SPV_KHR_ray_cull_mask + Capability::RayCullMaskKHR gated on allow_rt_pipeline.
        let mut m_cull_mask = minimal_header(0x0001_0400);
        let ext_bytes = b"SPV_KHR_ray_cull_mask\0";
        let ext_words: Vec<u32> = ext_bytes
            .chunks(4)
            .map(|c| {
                let mut arr = [0u8; 4];
                arr[..c.len()].copy_from_slice(c);
                u32::from_le_bytes(arr)
            })
            .collect();
        push_inst(&mut m_cull_mask, op::OP_EXTENSION, &ext_words);
        push_inst(&mut m_cull_mask, op::OP_CAPABILITY, &[rspirv::spirv::Capability::Shader as u32]);
        push_inst(&mut m_cull_mask, op::OP_CAPABILITY, &[rspirv::spirv::Capability::RayTracingKHR as u32]);
        push_inst(&mut m_cull_mask, op::OP_CAPABILITY, &[rspirv::spirv::Capability::RayCullMaskKHR as u32]);
        assert!(matches!(
            validate_spirv(&m_cull_mask),
            Err(ValidatorError::ForbiddenCapability { .. })
        ));
        validate_spirv_with_options(
            &m_cull_mask,
            &ValidatorOptions { allow_rt_pipeline: true, ..Default::default() },
        )
        .expect("SPV_KHR_ray_cull_mask + RayCullMaskKHR allowed when allow_rt_pipeline=true");

        // Wave 42 Cause 4: Capability::Matrix (0) must be accepted on the allowlist.
        let mut m_matrix = minimal_header(0x0001_0300);
        push_inst(&mut m_matrix, op::OP_CAPABILITY, &[rspirv::spirv::Capability::Shader as u32]);
        push_inst(&mut m_matrix, op::OP_CAPABILITY, &[rspirv::spirv::Capability::Matrix as u32]);
        validate_spirv(&m_matrix).expect("Capability::Matrix (0) must be allowed");

        // Wave 43: SPV_KHR_expect_assume + Capability::ExpectAssumeKHR must be accepted.
        let mut m_ea = minimal_header(0x0001_0300);
        let ea_bytes = b"SPV_KHR_expect_assume\0\0\0";
        let ea_words: Vec<u32> = ea_bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        push_inst(&mut m_ea, op::OP_EXTENSION, &ea_words);
        push_inst(&mut m_ea, op::OP_CAPABILITY, &[rspirv::spirv::Capability::Shader as u32]);
        push_inst(&mut m_ea, op::OP_CAPABILITY, &[rspirv::spirv::Capability::ExpectAssumeKHR as u32]);
        push_inst(&mut m_ea, 5630, &[1]); // OpAssumeTrueKHR %cond
        push_inst(&mut m_ea, 5631, &[2, 3, 4, 5]); // OpExpectKHR %ty %res %val %exp
        validate_spirv(&m_ea).expect("SPV_KHR_expect_assume + ExpectAssumeKHR must be allowed");
    }

    #[cfg(feature = "spirv-tools-cross-check")]
    #[test]
    fn slangc_unroll_loop_passes_spirv_tools_validator() {
        use spirv_tools::val::{self, Validator};
        use spirv_tools::TargetEnv;

        // SLANGC_UNROLL_LOOP_SPV is a real slangc 2026.8 compute
        // shader. Our hand validator accepts it after annotation;
        // upstream spirv-tools must also accept it (it's
        // structurally well-formed SPIR-V, just with an Unroll
        // LoopControl that we strict-mode-reject pre-annotation).
        let validator = val::create(Some(TargetEnv::Vulkan_1_2));
        let result = validator.validate(
            SLANGC_UNROLL_LOOP_SPV, None,
        );
        assert!(
            result.is_ok(),
            "spirv-tools rejected a fixture our validator accepts: {:?}",
            result.err(),
        );
    }
}
