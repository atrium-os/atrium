//! atrium-spv-frontend — SPIR-V → atrium-spv-ir.
//!
//! Parses SPIR-V via `rspirv::dr`, walks the module, and
//! produces an [`atrium_spv_ir::Module`] suitable for both
//! production backends to consume.
//!
//! # Spec references
//!
//! - [`docs/spec/tier2-renderer.md`] §6.1 — crate layout
//! - [`docs/spec/tier2-shader-codegen-constraints.md`] §A —
//!   frontend invariants (reject unstructured CFGs early,
//!   preserve SPIR-V source offsets, validate capabilities,
//!   one-shot structured-CFG recovery)
//!
//! # Phase status
//!
//! **Phase 1 v1.** Implements the narrow path the
//! phase-0 v0c interpreter handles: single-block fragment
//! shaders that store a constant `vec4<f32>` to an Output
//! variable and return. Sufficient to validate the
//! frontend-side architecture + integrate with the
//! Cranelift backend's first end-to-end demo. Opcode
//! coverage widens iteratively from here.
//!
//! Unsupported constructs return
//! [`FrontendError::Unsupported`] with a human-readable
//! description, which `atrium-spv-compile` translates to
//! `VK_ERROR_INVALID_SHADER_NV` for the app.
//!
//! # Architecture
//!
//! ```text
//!     SPIR-V bytes
//!          │
//!          ▼  rspirv::dr::Loader
//!     rspirv::dr::Module
//!          │
//!          ▼  Frontend::translate (this crate)
//!     atrium_spv_ir::Module
//! ```
//!
//! The frontend itself is split into:
//!
//! - [`types`]: SPIR-V type ids → [`atrium_spv_ir::Type`]
//! - [`constants`]: SPIR-V constant ids → IR constant ops
//! - [`interface`]: walk entry-points + variables to
//!   populate `Module::entry_points` + `Module::uniforms`
//!   + per-stage interface
//! - [`functions`]: SPIR-V function bodies → IR functions
//! - [`cfg`]: structured-CFG recovery (stub in v1; full
//!   implementation in v2)
//! - [`error`]: the [`FrontendError`] enum

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod cfg;
pub mod constants;
pub mod error;
pub mod functions;
mod buffer_block;
pub mod inline;
pub mod interface;
pub mod offsets;
pub mod types;

pub use error::FrontendError;
pub use offsets::OffsetTable;

use atrium_spv_ir::Module;
use rspirv::dr;

/// Top-level translation entry point.
///
/// Takes SPIR-V bytes, produces an
/// [`atrium_spv_ir::Module`]. Validates SPIR-V structural
/// invariants along the way; rejects unstructured CFGs
/// per constraint A1.
/// Per-SpecId override values supplied by the host (the
/// SPIR-V-side mirror of `VkSpecializationInfo`).  Each entry
/// maps the SPIR-V `SpecId` decoration's integer constant to
/// the raw 32-bit override value.  Boolean spec constants
/// interpret a non-zero override as `true`; i32 / u32 / f32
/// spec constants use the bit pattern directly (so an f32
/// override is `f32::to_bits(v)`).  Spec constants without an
/// override entry retain their SPIR-V-declared default.
pub type SpecOverrides = std::collections::HashMap<u32, u32>;

/// Translate SPIR-V to the IR using the SPIR-V-declared
/// default values for every spec constant.  Convenience
/// wrapper around [`translate_with_spec_overrides`].
pub fn translate(spirv: &[u8]) -> Result<Module, FrontendError> {
    translate_with_spec_overrides(spirv, &SpecOverrides::default())
}

/// Translate SPIR-V to the IR, applying host-supplied
/// spec-constant overrides.  `overrides` maps a SPIR-V
/// `SpecId` (the integer literal of the `Decoration::SpecId`
/// annotation on an `OpSpecConstant*`) to its replacement
/// 32-bit value.  Unmatched spec constants keep their
/// declared defaults.
pub fn translate_with_spec_overrides(
    spirv: &[u8],
    overrides: &SpecOverrides,
) -> Result<Module, FrontendError> {
    translate_with_options(spirv, &Options { spec_overrides: overrides.clone(), ..Options::default() })
}

/// Translation options.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Spec-constant overrides (see [`translate_with_spec_overrides`]).
    pub spec_overrides: SpecOverrides,
    /// Give `OpGroupNonUniform*` and the subgroup builtins real
    /// multi-lane semantics (`Op::Subgroup`, the `Subgroup*`
    /// builtin kinds) instead of lowering them to subgroupSize = 1.
    /// For GPU backends; the CPU backends need the default.
    pub native_subgroups: bool,
    /// Lay out built-in output blocks (`gl_PerVertex`) at the canonical
    /// offsets of [`interface::BUILTIN_BLOCK_POSITION`]. For GPU backends;
    /// the CPU tiers keep the default (such blocks are rejected).
    pub builtin_blocks: bool,
}

struct ExecModeIdLoader {
    inner: dr::Loader,
    extra_exec_modes: Vec<dr::Instruction>,
}

impl ExecModeIdLoader {
    fn new() -> Self {
        Self {
            inner: dr::Loader::new(),
            extra_exec_modes: Vec::new(),
        }
    }

    fn into_module(self) -> dr::Module {
        let mut m = self.inner.module();
        m.execution_modes.extend(self.extra_exec_modes);
        m
    }
}

impl rspirv::binary::Consumer for ExecModeIdLoader {
    fn initialize(&mut self) -> rspirv::binary::ParseAction {
        self.inner.initialize()
    }

    fn finalize(&mut self) -> rspirv::binary::ParseAction {
        self.inner.finalize()
    }

    fn consume_header(&mut self, header: dr::ModuleHeader) -> rspirv::binary::ParseAction {
        self.inner.consume_header(header)
    }

    fn consume_instruction(&mut self, inst: dr::Instruction) -> rspirv::binary::ParseAction {
        // rspirv 0.13's dr::Loader omits Op::ExecutionModeId (SPIR-V 1.6 LocalSizeId);
        // collect it here so interface extraction resolves LocalSizeId cleanly.
        if inst.class.opcode == rspirv::spirv::Op::ExecutionModeId {
            self.extra_exec_modes.push(inst);
            return rspirv::binary::ParseAction::Continue;
        }
        self.inner.consume_instruction(inst)
    }
}

/// Translate SPIR-V to the IR with `opts`.
pub fn translate_with_options(
    spirv: &[u8],
    opts: &Options,
) -> Result<Module, FrontendError> {
    let overrides = &opts.spec_overrides;
    // ── 0. Build the byte-offset table for source-position
    //       preservation through the IR (constraint A2).
    let offsets = OffsetTable::build(spirv)?;

    // ── 1. Parse via rspirv. ────────────────────────────────
    let mut loader = ExecModeIdLoader::new();
    rspirv::binary::parse_bytes(spirv, &mut loader)
        .map_err(|e| FrontendError::ParseFailed(format!("{e:?}")))?;
    let mut rspirv_module = loader.into_module();
    // Calls are inlined and old-style storage buffers rewritten at the SPIR-V
    // level, then the module is assembled and translated again so source
    // offsets match the binary translated.
    if inline::inline_calls(&mut rspirv_module)?
        || buffer_block::rewrite_buffer_blocks(&mut rspirv_module)?
    {
        use rspirv::binary::Assemble;
        let words = rspirv_module.assemble();
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        return translate_with_options(&bytes, opts);
    }

    // ── 2. Validate declared capabilities ───────────────────
    //
    // Per constraint A3, reject capabilities outside our
    // supported set. Phase 1 v1 only handles Shader (the
    // baseline Vulkan capability).
    for cap_inst in &rspirv_module.capabilities {
        if let Some(rspirv::dr::Operand::Capability(cap)) = cap_inst.operands.first() {
            use rspirv::spirv::Capability as C;
            let accepted = matches!(*cap,
                C::Matrix
                | C::Shader
                // Subgroup ops lower trivially at subgroupSize=1 or natively on GFX12.
                | C::GroupNonUniform
                | C::GroupNonUniformVote
                | C::GroupNonUniformArithmetic
                | C::GroupNonUniformBallot
                | C::GroupNonUniformShuffle
                | C::GroupNonUniformShuffleRelative
                | C::GroupNonUniformRotateKHR
                | C::GroupNonUniformClustered
                | C::GroupNonUniformQuad
                // SPV_KHR_float_controls2 & SPV_EXT_shader_atomic_float{,2}.
                | C::FloatControls2
                | C::AtomicFloat32AddEXT
                | C::AtomicFloat32MinMaxEXT
                // textureQueryLevels / textureSize etc.
                | C::ImageQuery
                // dFdxFine / dFdyCoarse etc. -- lowered to
                // zero (no quad dispatch), Arc 33.
                | C::DerivativeControl
                // OpDemoteToHelperInvocation / OpIsHelper-
                // InvocationEXT, both no-ops since Tier-2's
                // serial dispatcher has no helper concept
                // (Arc 65).
                | C::DemoteToHelperInvocation
                // Geometry / Tessellation are the SPIR-V-mandated
                // gate for reading `gl_PrimitiveId` in a fragment
                // shader (the builtin's "valid via" capability
                // list).  We don't implement geometry /
                // tessellation *stages* -- an OpEntryPoint with
                // those execution models still fails at stage
                // handling -- but accepting the capability lets a
                // fragment shader that reads gl_PrimitiveId
                // (which glslang emits with OpCapability Geometry)
                // through to the rasterizer, which supplies the
                // per-primitive index.
                | C::Geometry
                | C::Tessellation
                // gl_InstanceIndex / gl_BaseInstance / gl_BaseVertex /
                // gl_DrawID.
                | C::DrawParameters
                // Multiview (`BuiltIn::ViewIndex`).
                | C::MultiView
                // Subpass input attachments (`Dim::SubpassData`, `InputAttachmentIndex`).
                | C::InputAttachment
                // Descriptor indexing & NonUniform (SPV_EXT_descriptor_indexing / SPIR-V 1.5).
                | C::UniformBufferArrayDynamicIndexing
                | C::SampledImageArrayDynamicIndexing
                | C::StorageBufferArrayDynamicIndexing
                | C::StorageImageArrayDynamicIndexing
                | C::UniformTexelBufferArrayDynamicIndexing
                | C::StorageTexelBufferArrayDynamicIndexing
                | C::ShaderNonUniform
                | C::RuntimeDescriptorArray
                | C::UniformBufferArrayNonUniformIndexing
                | C::SampledImageArrayNonUniformIndexing
                | C::StorageBufferArrayNonUniformIndexing
                | C::StorageImageArrayNonUniformIndexing
                | C::UniformTexelBufferArrayNonUniformIndexing
                | C::StorageTexelBufferArrayNonUniformIndexing
                // Texel buffers (samplerBuffer / imageBuffer).
                | C::SampledBuffer
                | C::ImageBuffer
                // Extended storage image formats (r16ui, r16i, rg16f, etc.).
                | C::StorageImageExtendedFormats
                // Hardware ray tracing & ray queries (SPV_KHR_ray_query / SPV_KHR_ray_tracing).
                | C::RayQueryKHR
                | C::RayTracingKHR
                | C::RayTraversalPrimitiveCullingKHR
                | C::RayCullMaskKHR
                // 64-bit integer & atomic support (Int64 / Int64Atomics).
                | C::Int64
                | C::Int64Atomics
                // 16-bit float & storage buffer 16-bit access (Float16 / StorageBuffer16BitAccess).
                | C::Float16
                | C::StorageBuffer16BitAccess
                // 8-bit / 16-bit integers & 8/16-bit storage access.
                | C::Int8
                | C::Int16
                | C::StorageBuffer8BitAccess
                | C::UniformAndStorageBuffer8BitAccess
                | C::UniformAndStorageBuffer16BitAccess
                // Integer dot product (SPV_KHR_integer_dot_product).
                | C::DotProduct
                | C::DotProductInputAll
                | C::DotProductInput4x8Bit
                | C::DotProductInput4x8BitPacked
                // Vulkan Memory Model (SPV_KHR_vulkan_memory_model / SPIR-V 1.5).
                | C::VulkanMemoryModel
                | C::VulkanMemoryModelDeviceScope
                // Buffer device address / PhysicalStorageBuffer pointers (SPV_KHR_physical_storage_buffer).
                | C::PhysicalStorageBufferAddresses
                // Explicit workgroup memory layout (SPV_KHR_workgroup_memory_explicit_layout).
                | C::WorkgroupMemoryExplicitLayoutKHR
                | C::WorkgroupMemoryExplicitLayout8BitAccessKHR
                | C::WorkgroupMemoryExplicitLayout16BitAccessKHR
                // Texture arrays (`Dim1DArray`, `DimCubeArray`).
                | C::Sampled1D
                | C::Image1D
                | C::SampledCubeArray
                | C::ImageCubeArray
                // Optimization hints (SPV_KHR_expect_assume / VK_KHR_shader_expect_assume).
                | C::ExpectAssumeKHR
                // Wave 45: VK_KHR_shader_clock & VK_EXT_shader_subgroup_{vote,ballot}.
                | C::ShaderClockKHR
                | C::SubgroupVoteKHR
                | C::SubgroupBallotKHR);
            if !accepted {
                return Err(FrontendError::Unsupported(format!(
                    "capability {cap:?} not supported in phase-1 v1",
                )));
            }
        }
    }

    // ── 3. Index types + constants + variables ──────────────
    let type_ctx = types::TypeContext::build(&rspirv_module)?;
    // Resolve VkSpecializationInfo-style overrides: walk
    // OpDecorate * SpecId N to build a result_id -> override
    // map, then feed it into the constants pass so each
    // OpSpecConstant* sees the host-supplied value (if any)
    // in place of its SPIR-V-declared default.
    let mut spec_id_overrides: std::collections::HashMap<rspirv::spirv::Word, u32>
        = std::collections::HashMap::new();
    for inst in &rspirv_module.annotations {
        if inst.class.opcode != rspirv::spirv::Op::Decorate { continue; }
        let target = match inst.operands.first() {
            Some(rspirv::dr::Operand::IdRef(id)) => *id,
            _ => continue,
        };
        let kind = match inst.operands.get(1) {
            Some(rspirv::dr::Operand::Decoration(d)) => *d,
            _ => continue,
        };
        if kind != rspirv::spirv::Decoration::SpecId { continue; }
        let spec_id = match inst.operands.get(2) {
            Some(rspirv::dr::Operand::LiteralBit32(v)) => *v,
            _ => continue,
        };
        if let Some(value) = overrides.get(&spec_id).copied() {
            spec_id_overrides.insert(target, value);
        }
    }
    let const_ctx = constants::ConstantContext::build_with_spec_overrides(
        &rspirv_module, &type_ctx, &spec_id_overrides)?;
    let mut iface_ctx = interface::InterfaceContext::build_with_constants(
        &rspirv_module, &type_ctx, Some(&const_ctx),
    )?;
    iface_ctx.native_subgroups = opts.native_subgroups;
    if opts.builtin_blocks {
        iface_ctx.synthesize_builtin_blocks(&rspirv_module);
    }

    // Compute the OffsetTable index of each function's
    // OpFunction instruction. Module instructions appear
    // in this source-byte order:
    //   capabilities, extensions, ext_inst_imports,
    //   memory_model, entry_points, execution_modes,
    //   debug_string_source, debug_names,
    //   debug_module_processed, annotations,
    //   types_global_values,
    //   then each function (def, parameters, blocks
    //     (label + instructions), end).
    let pre_function_count =
          rspirv_module.capabilities.len()
        + rspirv_module.extensions.len()
        + rspirv_module.ext_inst_imports.len()
        + rspirv_module.memory_model.iter().count()
        + rspirv_module.entry_points.len()
        + rspirv_module.execution_modes.len()
        + rspirv_module.debug_string_source.len()
        + rspirv_module.debug_names.len()
        + rspirv_module.debug_module_processed.len()
        + rspirv_module.annotations.len()
        + rspirv_module.types_global_values.len();
    let mut function_start_indices = Vec::with_capacity(rspirv_module.functions.len());
    let mut running = pre_function_count;
    for func in &rspirv_module.functions {
        function_start_indices.push(running);
        // OpFunction itself + parameters + each block's
        // (OpLabel + instructions) + OpFunctionEnd.
        running += 1; // OpFunction
        running += func.parameters.len();
        for block in &func.blocks {
            running += block.label.iter().count();
            running += block.instructions.len();
        }
        running += func.end.iter().count();
    }

    // ── 4. Translate functions ──────────────────────────────
    let functions = functions::translate_all(
        &rspirv_module,
        &type_ctx,
        &const_ctx,
        &iface_ctx,
        &offsets,
        &function_start_indices,
    )?;

    // ── 5. Assemble the Module ──────────────────────────────
    //
    // Patch entry_point.function_index now that the function
    // vector is laid out. The interface pass left them as
    // 0 placeholders.
    let entry_points = functions::patch_entry_point_indices(
        &rspirv_module, &iface_ctx,
    );
    let module = Module {
        functions,
        entry_points,
        uniforms: iface_ctx.uniforms,
        push_constants_size: iface_ctx.push_constants_size,
        vertex_inputs: iface_ctx.vertex_inputs,
        varyings: iface_ctx.varyings,
    };
    Ok(module)
}

#[cfg(test)]
mod tests {
    use super::translate;
    use atrium_spv_ir::{Op, Type, VecElement};
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionModel, FunctionControl, MemoryModel,
        StorageClass,
    };

    #[test]
    fn glsl_vector_smax_and_sclamp_emit_vector_bool_select_cond() {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::Int64);
        let glsl = b.ext_inst_import("GLSL.std.450");
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let u32_t = b.type_int(32, 0);
        let i64_t = b.type_int(64, 1);
        let v3_i64 = b.type_vector(i64_t, 3);
        let fn_t = b.type_function(void, []);

        let arr = b.type_runtime_array(v3_i64);
        b.decorate(arr, Decoration::ArrayStride, [Operand::LiteralBit32(32)]);
        let st = b.type_struct([arr]);
        b.decorate(st, Decoration::Block, []);
        b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let p_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
        let p_v3 = b.type_pointer(None, StorageClass::StorageBuffer, v3_i64);
        let ssbo = b.variable(p_st, None, StorageClass::StorageBuffer, None);
        b.decorate(ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

        let c0 = b.constant_bit32(u32_t, 0);
        let c1 = b.constant_bit32(u32_t, 1);
        let c2 = b.constant_bit32(u32_t, 2);

        let main = b
            .begin_function(void, None, FunctionControl::NONE, fn_t)
            .unwrap();
        b.begin_block(None).unwrap();
        let p0 = b.access_chain(p_v3, None, ssbo, [c0, c0]).unwrap();
        let p1 = b.access_chain(p_v3, None, ssbo, [c0, c1]).unwrap();
        let p2 = b.access_chain(p_v3, None, ssbo, [c0, c2]).unwrap();
        let x = b.load(v3_i64, None, p0, None, []).unwrap();
        let y = b.load(v3_i64, None, p1, None, []).unwrap();
        let lo = b.load(v3_i64, None, p2, None, []).unwrap();
        // SMax(42) and SClamp(45) on i64vec3
        let mx = b
            .ext_inst(v3_i64, None, glsl, 42, [Operand::IdRef(x), Operand::IdRef(y)])
            .unwrap();
        let cl = b
            .ext_inst(
                v3_i64,
                None,
                glsl,
                45,
                [Operand::IdRef(mx), Operand::IdRef(lo), Operand::IdRef(y)],
            )
            .unwrap();
        b.store(p2, cl, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, main, "main", []);

        let words = b.module().assemble();
        let spv: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let m = translate(&spv).expect("translate");
        let f = &m.functions[0];
        let want_cond_ty = Type::Vec3(VecElement::U32);

        let mut sgt_count = 0usize;
        let mut slt_count = 0usize;
        for inst in &f.blocks[&f.entry_block].insts {
            match &inst.op {
                Op::SGt(_, _) => {
                    sgt_count += 1;
                    assert_eq!(
                        inst.result.as_ref().map(|v| &v.ty),
                        Some(&want_cond_ty),
                        "vector SMax/SClamp SGt must emit bvec3 condition"
                    );
                }
                Op::SLt(_, _) => {
                    slt_count += 1;
                    assert_eq!(
                        inst.result.as_ref().map(|v| &v.ty),
                        Some(&want_cond_ty),
                        "vector SClamp SLt must emit bvec3 condition"
                    );
                }
                _ => {}
            }
        }
        assert_eq!(sgt_count, 2, "expected 2 SGt compares (SMax + SClamp max half)");
        assert_eq!(slt_count, 1, "expected 1 SLt compare (SClamp min half)");
    }

    #[test]
    fn wave42_spv_khr_non_semantic_info_ext_inst_is_ignored() {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.extension("SPV_KHR_non_semantic_info");
        let nonsem = b.ext_inst_import("NonSemantic.Shader.DebugInfo.100");
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let u32_t = b.type_int(32, 0);
        let c0 = b.constant_bit32(u32_t, 0);
        let fn_t = b.type_function(void, []);

        let main = b
            .begin_function(void, None, FunctionControl::NONE, fn_t)
            .unwrap();
        b.begin_block(None).unwrap();
        // DebugFunction / DebugLine style NonSemantic OpExtInst returning void.
        b.ext_inst(void, None, nonsem, 103, [Operand::IdRef(c0)])
            .unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, main, "main", []);

        let words = b.module().assemble();
        let spv: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let m = translate(&spv).expect("NonSemantic OpExtInst must translate cleanly");
        assert_eq!(m.functions.len(), 1);
    }

    #[test]
    fn wave43_spv_khr_expect_assume_and_subgroup_uniform_control_flow() {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 5);
        b.capability(Capability::Shader);
        b.capability(Capability::ExpectAssumeKHR);
        b.extension("SPV_KHR_expect_assume");
        b.extension("SPV_KHR_subgroup_uniform_control_flow");
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let bool_t = b.type_bool();
        let u32_t = b.type_int(32, 0);
        let c_true = b.constant_true(bool_t);
        let c7 = b.constant_bit32(u32_t, 7);
        let c9 = b.constant_bit32(u32_t, 9);
        let c1 = b.constant_bit32(u32_t, 1);

        // Storage buffer { u32 out_val; }
        let arr_t = b.type_runtime_array(u32_t);
        b.decorate(arr_t, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
        let struct_t = b.type_struct([u32_t]);
        b.decorate(struct_t, Decoration::Block, []);
        b.member_decorate(struct_t, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, struct_t);
        let ptr_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
        let var = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
        b.decorate(var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(var, Decoration::Binding, [Operand::LiteralBit32(0)]);
        let c0_i = b.constant_bit32(u32_t, 0);
        let fn_t = b.type_function(void, []);

        let main = b
            .begin_function(void, None, FunctionControl::NONE, fn_t)
            .unwrap();
        b.begin_block(None).unwrap();
        b.assume_true_khr(c_true).unwrap();
        let exp = b.expect_khr(u32_t, None, c7, c9).unwrap();
        let sum = b.i_add(u32_t, None, exp, c1).unwrap();
        let elem = b
            .access_chain(ptr_u32, None, var, [c0_i])
            .unwrap();
        b.store(elem, sum, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();

        b.entry_point(ExecutionModel::GLCompute, main, "main", [var]);
        b.execution_mode(
            main,
            rspirv::spirv::ExecutionMode::SubgroupUniformControlFlowKHR,
            [],
        );

        let words = b.module().assemble();
        let spv: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let m = translate(&spv).expect("SPV_KHR_expect_assume must translate cleanly");
        let entry_blk = &m.functions[0].blocks[&m.functions[0].entry_block];
        assert!(
            entry_blk
                .insts
                .iter()
                .any(|inst| matches!(inst.op, Op::IAdd(_, _))),
            "expected OpIAdd using OpExpectKHR value in entry block"
        );
    }
}


