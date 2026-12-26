//! Entry-point + interface discovery.
//!
//! Walks `OpEntryPoint`, `OpDecorate`, and `OpVariable`
//! instructions to populate the module-level interface
//! fields: entry points + uniforms + push-constants +
//! per-stage I/O variables.
//!
//! Phase 1 v1 handles only the narrow case the v0c
//! interpreter exercises: a single fragment entry-point
//! with one Output variable. Wider discovery (descriptor
//! sets, per-binding decorations, vertex attribute
//! locations, etc.) lands as needed.

use std::collections::{HashMap, HashSet};

use atrium_spv_ir::{
    DescriptorArrayKind, EntryPoint, ShaderStage, UniformBinding, Varying, VertexInput,
};
use rspirv::dr::{Module, Operand};
use rspirv::spirv::{Decoration, ExecutionModel, Op as SpvOp, StorageClass as SpvStorageClass, Word};

use crate::error::FrontendError;
use crate::types::TypeContext;

/// Discovered interface for the module.
#[derive(Debug, Default)]
pub struct InterfaceContext {
    /// Discovered entry points.
    pub entry_points: Vec<EntryPoint>,
    /// Per-entry-point: function id (SPIR-V) → index into
    /// the `entry_points` vector. Lets later passes find
    /// "which entry point is this function?" cheaply.
    pub entry_function_ids: HashMap<Word, usize>,
    /// Uniform bindings.
    pub uniforms: Vec<UniformBinding>,
    /// Total push-constants size in bytes (computed from
    /// the PushConstant variable's struct type, or 0 if
    /// none).
    pub push_constants_size: u32,
    /// Vertex-stage inputs.
    pub vertex_inputs: Vec<VertexInput>,
    /// Inter-stage varyings.
    pub varyings: Vec<Varying>,
    /// SPIR-V Variable id → (storage class, pointee type
    /// id). Used by function translation to figure out
    /// what each `OpStore`/`OpLoad` is touching.
    pub variables: HashMap<Word, (SpvStorageClass, Word)>,
    /// SPIR-V struct id → list of `(member_byte_offset,
    /// member_type_id)` in declaration order. Populated for
    /// every `OpTypeStruct` whose members carry an explicit
    /// `OpMemberDecorate Offset N` annotation (i.e. blocks
    /// in Uniform / PushConstant / StorageBuffer storage).
    /// `OpAccessChain` translation consults this map to
    /// resolve member indices to constant byte offsets per
    /// constraint B5.
    pub struct_layouts: HashMap<Word, Vec<StructMember>>,
    /// SPIR-V variable id of the (singleton) push-constant
    /// block, if any. SPIR-V allows at most one such
    /// variable per entry point.
    pub push_constant_var: Option<Word>,
    /// Workgroup-storage variables in this module.  Each maps
    /// to its byte offset within the per-workgroup scratch
    /// buffer that the dispatcher allocates and passes via the
    /// `workgroup_buf` ABI slot.  Offsets are assigned in
    /// declaration order, packed (no padding beyond the
    /// natural alignment of each type's size).
    pub workgroup_var_offset: HashMap<Word, u32>,
    /// Total size of the per-workgroup scratch buffer in
    /// bytes (sum of all workgroup-storage variables).
    pub workgroup_size: u32,
    /// SPIR-V variable id → `(set, binding)` from `OpDecorate`
    /// `DescriptorSet`/`Binding`. Function translation uses
    /// this for image/sampler `OpLoad` — those become
    /// `Op::ImageHandle { set, binding }` rather than a
    /// memory load, since descriptor-bound resources aren't
    /// loadable byte regions.
    pub var_binding: HashMap<Word, (u32, u32)>,
    /// Subset of `var_binding`: SPIR-V var ids whose storage
    /// class is exactly `StorageBuffer` (SSBOs).  Used by
    /// `Function::ssbo_bindings` to filter out
    /// `UniformConstant` entries (storage images, samplers)
    /// that share the descriptor-set/binding decoration but
    /// must NOT be treated as descriptor-table SSBO slots by
    /// the backends' multi-binding compute prologue.  Without
    /// this filter a shader with one SSBO + one storage image
    /// presents `ssbo_bindings.len() == 2` to the backend,
    /// which then misreads the SSBO pointer-param as a
    /// descriptor-table base and dereferences garbage.
    pub storage_buffer_vars: std::collections::HashSet<Word>,
    /// Subset of `var_binding`: SPIR-V var ids whose storage
    /// class is `StorageClass::Uniform` (UBOs, distinct from
    /// opaque `UniformConstant` image/sampler handles).
    pub uniform_buffer_vars: std::collections::HashSet<Word>,
    /// SPIR-V variable id → byte offset within the VS's
    /// `out_varyings` buffer for Location-decorated
    /// `Output`-storage variables.  Vars are sorted by
    /// Location decoration; each gets `prefix_sum(byte_size)`
    /// as its offset.  Consumed by the backend's VS function
    /// translator to route `OpStore` through a `Variable` of
    /// this kind into `params[7] + offset` rather than into
    /// `params[6]` (out_position).  BuiltIn outputs
    /// (`gl_Position`) are NOT in this map -- they stay on
    /// the legacy out_position path through `builtin_vars`.
    pub output_varying_byte_offset: HashMap<Word, u32>,
    /// SPIR-V variable id → byte offset within the
    /// per-vertex / per-fragment `Input` buffer for
    /// Location-decorated `Input`-storage variables.  Same
    /// shape as `output_varying_byte_offset` but for the
    /// read side.  For VS this maps onto `in_attributes`
    /// (params[0]); for FS onto `in_varyings` (params[0]).
    /// Without this, the generic `(stage, Input) -> params[0]`
    /// rule sends every load to offset 0 -- a shader with
    /// two Inputs at Locations 0 and 1 would read both from
    /// the same bytes.
    pub input_varying_byte_offset: HashMap<Word, u32>,
    /// Total bytes of all Location-decorated `Output` varyings (the
    /// prefix-sum end of `output_varying_byte_offset`). The per-vertex
    /// interpolant stride; 0 when the stage emits no Location varyings.
    pub output_varying_total_bytes: u32,
    /// SPIR-V variable id → recognised stage built-in.  Set
    /// from `OpDecorate <var> BuiltIn <kind>`; consumed by
    /// function translation to lower an `OpLoad` through one
    /// of these variables into `Op::LoadBuiltin(kind)` rather
    /// than going through memory.
    pub builtin_vars: HashMap<Word, atrium_spv_ir::BuiltinKind>,
    /// Per-function `LocalSize` SPIR-V execution mode, if
    /// declared. Compute shaders set this via `OpExecutionMode
    /// %main LocalSize x y z`; other stages don't have it.
    /// The Function translator stamps this on each Function
    /// in IR so the backend can fold it into
    /// `gl_GlobalInvocationID` codegen.
    pub local_sizes: HashMap<Word, (u32, u32, u32)>,
    /// SPIR-V OpExtInstImport result ids that map to the
    /// GLSL.std.450 extended instruction set.  Used by the
    /// function translator to distinguish OpExtInst calls
    /// into GLSL.std.450 (which we handle) from other sets
    /// (which we reject).
    pub glsl_std_450_imports: std::collections::HashSet<Word>,
    /// SPIR-V `OpExtInstImport` result ids whose set name starts with
    /// `"NonSemantic."` (`SPV_KHR_non_semantic_info`). Calls into these sets
    /// carry auxiliary debug/info metadata and are ignored during lowering.
    pub non_semantic_imports: std::collections::HashSet<Word>,
    /// SPIR-V variable id of the `Output`-storage variable
    /// decorated `BuiltIn FragDepth`, if the fragment shader
    /// writes `gl_FragDepth`.  Unlike input builtins (which go
    /// through `builtin_vars` + `Op::LoadBuiltin`), this is an
    /// output the shader STORES to: the function translator
    /// records its ValueId on `Function::frag_depth_output` so
    /// the backend routes the store to the `out_depth` pointer.
    pub frag_depth_var: Option<Word>,
    /// SPIR-V variable id of the `Output`-storage variable decorated
    /// `BuiltIn SampleMask`, if the fragment shader writes `gl_SampleMask`.
    pub sample_mask_var: Option<Word>,
    /// Translate `OpGroupNonUniform*` and the subgroup builtins
    /// with real multi-lane semantics (`Op::Subgroup`), for GPU
    /// backends.  False (the default) lowers them to
    /// subgroupSize = 1 for the serial CPU dispatcher.
    pub native_subgroups: bool,
    /// SPIR-V SSA IDs decorated with `Decoration::NonUniform`.
    pub non_uniform_ids: HashSet<Word>,
    /// SPIR-V descriptor-array `OpVariable` IDs -> descriptor array metadata.
    pub descriptor_array_vars: HashMap<Word, DescriptorArrayInfo>,
    /// SPIR-V `OpVariable` IDs with an optional initializer constant ID.
    pub var_initializers: HashMap<Word, Word>,
}

/// Metadata for a descriptor-array `OpVariable` discovered during interface scanning.
#[derive(Debug, Clone, Copy)]
pub struct DescriptorArrayInfo {
    /// Descriptor set.
    pub set: u32,
    /// Binding within the set.
    pub binding: u32,
    /// Kind of descriptors stored in the array.
    pub kind: DescriptorArrayKind,
    /// Compile-time element count for `OpTypeArray`, or `None` for `OpTypeRuntimeArray`.
    pub array_len: Option<u32>,
    /// SPIR-V type id of each element in the array (`OpTypeStruct`, `OpTypeImage`, etc.).
    pub elem_type_id: Word,
}

/// One member of an `OpTypeStruct` annotated with an
/// explicit byte offset.
#[derive(Debug, Clone)]
pub struct StructMember {
    /// `OpMemberDecorate Offset` literal.
    pub byte_offset: u32,
    /// SPIR-V id of the member's type (looked up via
    /// [`TypeContext::get`] to materialise an IR `Type`).
    pub type_id: Word,
    /// `OpMemberDecorate MatrixStride` literal, if any.
    pub matrix_stride: Option<u32>,
    /// True if `OpMemberDecorate RowMajor` is set on this member.
    pub row_major: bool,
}

impl InterfaceContext {
    /// Build by walking the module.
    pub fn build(
        module: &Module,
        types: &TypeContext,
    ) -> Result<Self, FrontendError> {
        Self::build_with_constants(module, types, None)
    }

    /// Same as [`build`] but with an optional `ConstantContext`
    /// so `OpExecutionModeId` can resolve `LocalSizeId` operand
    /// ids to literal values.  When `constants` is `None` the
    /// ExecutionModeId path is ignored (which matches the
    /// pre-Arc-53 behaviour).
    pub fn build_with_constants(
        module: &Module,
        types: &TypeContext,
        constants: Option<&crate::constants::ConstantContext>,
    ) -> Result<Self, FrontendError> {
        let mut ctx = InterfaceContext::default();
        // Locals: (spv_var_id, location, byte_size) for
        // Location-decorated Output / Input vars.  Sorted +
        // offset-assigned at end of the walk.
        let mut output_var_loc_size: Vec<(Word, u32, u32)> = Vec::new();
        let mut input_var_loc_size: Vec<(Word, u32, u32)> = Vec::new();

        // OpExtInstImport: record result_ids whose set name
        // is "GLSL.std.450" so the function translator can
        // dispatch OpExtInst calls against the right set.
        for inst in &module.ext_inst_imports {
            if inst.class.opcode != SpvOp::ExtInstImport { continue; }
            let Some(result_id) = inst.result_id else { continue };
            let name = match inst.operands.first() {
                Some(Operand::LiteralString(s)) => s.clone(),
                _ => continue,
            };
            if name == "GLSL.std.450" {
                ctx.glsl_std_450_imports.insert(result_id);
            } else if name.starts_with("NonSemantic.") {
                ctx.non_semantic_imports.insert(result_id);
            }
        }

        // Entry points.
        for inst in &module.entry_points {
            if inst.class.opcode != SpvOp::EntryPoint { continue; }
            let stage = read_execution_model(&inst.operands, 0)?;
            let fn_id = read_id_ref(&inst.operands, 1)?;
            let name = read_string(&inst.operands, 2)?;
            let stage = translate_stage(stage)?;
            let entry = EntryPoint {
                stage,
                function_index: 0, // patched up after functions translate
                name: name.clone(),
            };
            ctx.entry_function_ids.insert(fn_id, ctx.entry_points.len());
            ctx.entry_points.push(entry);
        }

        // Execution modes -- pull LocalSize for compute
        // entry points so the backend can fold it into
        // gl_GlobalInvocationID codegen.
        //
        // Arc 53: also handle `OpExecutionModeId` with
        // `LocalSizeId` (the spec-constant variant).  Three
        // ID operands reference resolved constants; we look
        // each one up in the constants context and read the
        // i32 / u32 value out.  Without a constants context
        // we silently skip the ExecutionModeId path -- matches
        // the pre-Arc-53 behaviour.
        //
        // NOTE (Arc 78): the rspirv 0.13 loader currently
        // refuses modules containing OpExecutionModeId
        // (it's not in its dr::loader dispatch table -- only
        // OpExecutionMode is).  So this branch is defensive:
        // it lights up only if a future rspirv release admits
        // OpExecutionModeId into `module.execution_modes`.
        // A direct integration test would need to bypass
        // rspirv's loader, or wait for the upstream fix.
        for inst in &module.execution_modes {
            let fn_id = read_id_ref(&inst.operands, 0)?;
            let mode = match inst.operands.get(1) {
                Some(Operand::ExecutionMode(m)) => *m,
                _ => continue,
            };
            match (inst.class.opcode, mode) {
                (SpvOp::ExecutionMode, rspirv::spirv::ExecutionMode::LocalSize) => {
                    let x = match inst.operands.get(2) {
                        Some(Operand::LiteralBit32(v)) => *v,
                        _ => continue,
                    };
                    let y = match inst.operands.get(3) {
                        Some(Operand::LiteralBit32(v)) => *v,
                        _ => continue,
                    };
                    let z = match inst.operands.get(4) {
                        Some(Operand::LiteralBit32(v)) => *v,
                        _ => continue,
                    };
                    ctx.local_sizes.insert(fn_id, (x, y, z));
                }
                (SpvOp::ExecutionModeId,
                 rspirv::spirv::ExecutionMode::LocalSizeId) => {
                    let constants = match constants {
                        Some(c) => c,
                        None => continue,
                    };
                    let resolve = |idx: usize| -> Option<u32> {
                        let id = match inst.operands.get(idx) {
                            Some(Operand::IdRef(id)) => *id,
                            _ => return None,
                        };
                        let sc = constants.get(id)?;
                        if let crate::constants::ConstantKind::Scalar(
                            atrium_spv_ir::Op::ConstInt { value, .. }) = &sc.kind
                        {
                            Some(*value as u32)
                        } else {
                            None
                        }
                    };
                    let (x, y, z) = match (resolve(2), resolve(3), resolve(4)) {
                        (Some(x), Some(y), Some(z)) => (x, y, z),
                        _ => continue,
                    };
                    ctx.local_sizes.insert(fn_id, (x, y, z));
                }
                _ => {}
            }
        }

        // Variables. Walk types_global_values for
        // OpVariable.
        for inst in &module.types_global_values {
            if inst.class.opcode != SpvOp::Variable { continue; }
            let var_id = inst.result_id.ok_or_else(|| FrontendError::Malformed(
                "OpVariable without result id".to_string()))?;
            let storage = match inst.operands.first() {
                Some(Operand::StorageClass(sc)) => *sc,
                other => return Err(FrontendError::Malformed(format!(
                    "OpVariable: expected StorageClass, got {other:?}",
                ))),
            };
            // The variable's result type is a pointer type
            // whose pointee is the actual data shape.
            let ptr_ty_id = inst.result_type.ok_or_else(|| FrontendError::Malformed(
                "OpVariable without result type".to_string()))?;
            let ptr_inst = types.get_raw(ptr_ty_id)?;
            if ptr_inst.class.opcode != SpvOp::TypePointer {
                return Err(FrontendError::Malformed(format!(
                    "OpVariable's result type {ptr_ty_id} is not a pointer",
                )));
            }
            // pointer pointee is operand 1 of TypePointer
            let pointee_id = match ptr_inst.operands.get(1) {
                Some(Operand::IdRef(id)) => *id,
                other => return Err(FrontendError::Malformed(format!(
                    "TypePointer pointee operand: {other:?}",
                ))),
            };
            ctx.variables.insert(var_id, (storage, pointee_id));
            if let Some(Operand::IdRef(init_id)) = inst.operands.get(1) {
                ctx.var_initializers.insert(var_id, *init_id);
            }
        }

        // Member decorations: collect `Offset` literals
        // for every OpTypeStruct. Used by AccessChain
        // resolution to flatten member indices → byte
        // offsets (constraint B5).
        let mut member_offsets: HashMap<(Word, u32), u32> = HashMap::new();
        let mut member_matrix_strides: HashMap<(Word, u32), u32> = HashMap::new();
        let mut member_row_major: HashMap<(Word, u32), bool> = HashMap::new();
        for inst in &module.annotations {
            if inst.class.opcode != SpvOp::MemberDecorate { continue; }
            // Operands: struct_id, member_idx, Decoration, [literal].
            let struct_id = read_id_ref(&inst.operands, 0)?;
            let member_idx = match inst.operands.get(1) {
                Some(Operand::LiteralBit32(v)) => *v,
                _ => continue,
            };
            let kind = match inst.operands.get(2) {
                Some(Operand::Decoration(d)) => *d,
                _ => continue,
            };
            match kind {
                Decoration::Offset => {
                    if let Some(Operand::LiteralBit32(off)) = inst.operands.get(3) {
                        member_offsets.insert((struct_id, member_idx), *off);
                    }
                }
                Decoration::MatrixStride => {
                    if let Some(Operand::LiteralBit32(stride)) = inst.operands.get(3) {
                        member_matrix_strides.insert((struct_id, member_idx), *stride);
                    }
                }
                Decoration::RowMajor => {
                    member_row_major.insert((struct_id, member_idx), true);
                }
                Decoration::ColMajor => {
                    member_row_major.insert((struct_id, member_idx), false);
                }
                _ => {}
            }
        }

        // Now walk OpTypeStruct in the global type table
        // and build struct_layouts. We only retain structs
        // whose members all carry an explicit Offset.
        for inst in &module.types_global_values {
            if inst.class.opcode != SpvOp::TypeStruct { continue; }
            let Some(struct_id) = inst.result_id else { continue };
            let mut members = Vec::with_capacity(inst.operands.len());
            let mut all_have_offsets = true;
            for (idx, op) in inst.operands.iter().enumerate() {
                let type_id = match op {
                    Operand::IdRef(id) => *id,
                    _ => { all_have_offsets = false; break; }
                };
                match member_offsets.get(&(struct_id, idx as u32)) {
                    Some(off) => members.push(StructMember {
                        byte_offset: *off,
                        type_id,
                        matrix_stride: member_matrix_strides.get(&(struct_id, idx as u32)).copied(),
                        row_major: member_row_major.get(&(struct_id, idx as u32)).copied().unwrap_or(false),
                    }),
                    None => { all_have_offsets = false; break; }
                }
            }
            if all_have_offsets && !members.is_empty() {
                ctx.struct_layouts.insert(struct_id, members);
            }
        }

        // Per-binding decorations (set / binding /
        // location). Phase 1 v1: we collect what's there
        // but only the structures below are populated when
        // the matching variable + type info is available.
        let mut decorations: HashMap<Word, VarDecorations> = HashMap::new();
        let mut block_structs: std::collections::HashSet<Word> = std::collections::HashSet::new();
        for inst in &module.annotations {
            if inst.class.opcode != SpvOp::Decorate { continue; }
            let target = read_id_ref(&inst.operands, 0)?;
            let kind = match inst.operands.get(1) {
                Some(Operand::Decoration(d)) => *d,
                _ => continue,
            };
            if kind == Decoration::Block {
                block_structs.insert(target);
            }
            let d = decorations.entry(target).or_default();
            match kind {
                Decoration::DescriptorSet => {
                    if let Some(Operand::LiteralBit32(v)) = inst.operands.get(2) {
                        d.descriptor_set = Some(*v);
                    }
                }
                Decoration::Binding => {
                    if let Some(Operand::LiteralBit32(v)) = inst.operands.get(2) {
                        d.binding = Some(*v);
                    }
                }
                Decoration::Location => {
                    if let Some(Operand::LiteralBit32(v)) = inst.operands.get(2) {
                        d.location = Some(*v);
                    }
                }
                Decoration::InputAttachmentIndex => {
                    match inst.operands.get(2) {
                        Some(Operand::LiteralBit32(v)) if (*v as i32) >= 0 => {
                            d.input_attachment_index = Some(*v);
                        }
                        Some(other) => {
                            return Err(FrontendError::Malformed(format!(
                                "Decoration::InputAttachmentIndex expected non-negative LiteralBit32, got {other:?}",
                            )));
                        }
                        None => {
                            return Err(FrontendError::Malformed(
                                "Decoration::InputAttachmentIndex missing index operand".to_string(),
                            ));
                        }
                    }
                }
                Decoration::Flat => d.flat = true,
                Decoration::NoPerspective => d.noperspective = true,
                Decoration::NonUniform => {
                    ctx.non_uniform_ids.insert(target);
                }
                Decoration::BuiltIn => {
                    if let Some(Operand::BuiltIn(b)) = inst.operands.get(2) {
                        use rspirv::spirv::BuiltIn as SpvBuiltIn;
                        let mapped = match b {
                            SpvBuiltIn::WorkgroupId =>
                                Some(atrium_spv_ir::BuiltinKind::WorkgroupId),
                            SpvBuiltIn::NumWorkgroups =>
                                Some(atrium_spv_ir::BuiltinKind::NumWorkgroups),
                            SpvBuiltIn::LocalInvocationId =>
                                Some(atrium_spv_ir::BuiltinKind::LocalInvocationId),
                            SpvBuiltIn::GlobalInvocationId =>
                                Some(atrium_spv_ir::BuiltinKind::GlobalInvocationId),
                            SpvBuiltIn::LocalInvocationIndex =>
                                Some(atrium_spv_ir::BuiltinKind::LocalInvocationIndex),
                            SpvBuiltIn::WorkgroupSize =>
                                Some(atrium_spv_ir::BuiltinKind::WorkgroupSize),
                            SpvBuiltIn::VertexIndex =>
                                Some(atrium_spv_ir::BuiltinKind::VertexIndex),
                            SpvBuiltIn::InstanceIndex =>
                                Some(atrium_spv_ir::BuiltinKind::InstanceIndex),
                            SpvBuiltIn::BaseInstance =>
                                Some(atrium_spv_ir::BuiltinKind::BaseInstance),
                            SpvBuiltIn::BaseVertex =>
                                Some(atrium_spv_ir::BuiltinKind::BaseVertex),
                            SpvBuiltIn::DrawIndex =>
                                Some(atrium_spv_ir::BuiltinKind::DrawIndex),
                            SpvBuiltIn::FrontFacing =>
                                Some(atrium_spv_ir::BuiltinKind::FrontFacing),
                            SpvBuiltIn::PrimitiveId =>
                                Some(atrium_spv_ir::BuiltinKind::PrimitiveId),
                            SpvBuiltIn::ViewIndex =>
                                Some(atrium_spv_ir::BuiltinKind::ViewIndex),
                            SpvBuiltIn::FragCoord =>
                                Some(atrium_spv_ir::BuiltinKind::FragCoord),
                            SpvBuiltIn::HelperInvocation =>
                                Some(atrium_spv_ir::BuiltinKind::HelperInvocation),
                            SpvBuiltIn::SubgroupSize =>
                                Some(atrium_spv_ir::BuiltinKind::SubgroupSize),
                            SpvBuiltIn::SubgroupLocalInvocationId =>
                                Some(atrium_spv_ir::BuiltinKind::SubgroupLocalInvocationId),
                            SpvBuiltIn::SubgroupId =>
                                Some(atrium_spv_ir::BuiltinKind::SubgroupId),
                            SpvBuiltIn::NumSubgroups =>
                                Some(atrium_spv_ir::BuiltinKind::NumSubgroups),
                            SpvBuiltIn::SubgroupEqMask =>
                                Some(atrium_spv_ir::BuiltinKind::SubgroupEqMask),
                            SpvBuiltIn::SubgroupGeMask =>
                                Some(atrium_spv_ir::BuiltinKind::SubgroupGeMask),
                            SpvBuiltIn::SubgroupGtMask =>
                                Some(atrium_spv_ir::BuiltinKind::SubgroupGtMask),
                            SpvBuiltIn::SubgroupLeMask =>
                                Some(atrium_spv_ir::BuiltinKind::SubgroupLeMask),
                            SpvBuiltIn::SubgroupLtMask =>
                                Some(atrium_spv_ir::BuiltinKind::SubgroupLtMask),
                            SpvBuiltIn::LaunchIdKHR =>
                                Some(atrium_spv_ir::BuiltinKind::LaunchId),
                            SpvBuiltIn::LaunchSizeKHR =>
                                Some(atrium_spv_ir::BuiltinKind::LaunchSize),
                            SpvBuiltIn::WorldRayOriginKHR =>
                                Some(atrium_spv_ir::BuiltinKind::WorldRayOrigin),
                            SpvBuiltIn::WorldRayDirectionKHR =>
                                Some(atrium_spv_ir::BuiltinKind::WorldRayDirection),
                            SpvBuiltIn::ObjectRayOriginKHR =>
                                Some(atrium_spv_ir::BuiltinKind::ObjectRayOrigin),
                            SpvBuiltIn::ObjectRayDirectionKHR =>
                                Some(atrium_spv_ir::BuiltinKind::ObjectRayDirection),
                            SpvBuiltIn::RayTminKHR =>
                                Some(atrium_spv_ir::BuiltinKind::RayTmin),
                            SpvBuiltIn::RayTmaxKHR =>
                                Some(atrium_spv_ir::BuiltinKind::RayTmax),
                            SpvBuiltIn::InstanceCustomIndexKHR =>
                                Some(atrium_spv_ir::BuiltinKind::InstanceCustomIndex),
                            SpvBuiltIn::InstanceId =>
                                Some(atrium_spv_ir::BuiltinKind::InstanceId),
                            SpvBuiltIn::HitKindKHR =>
                                Some(atrium_spv_ir::BuiltinKind::HitKind),
                            SpvBuiltIn::IncomingRayFlagsKHR =>
                                Some(atrium_spv_ir::BuiltinKind::IncomingRayFlags),
                            SpvBuiltIn::CullMaskKHR =>
                                Some(atrium_spv_ir::BuiltinKind::CullMask),
                            SpvBuiltIn::RayGeometryIndexKHR =>
                                Some(atrium_spv_ir::BuiltinKind::RayGeometryIndex),
                            SpvBuiltIn::ObjectToWorldKHR =>
                                Some(atrium_spv_ir::BuiltinKind::ObjectToWorld),
                            SpvBuiltIn::WorldToObjectKHR =>
                                Some(atrium_spv_ir::BuiltinKind::WorldToObject),
                            // Remaining builtins (e.g. Position, the VS
                            // output) flow through the varying / output
                            // paths; skip.
                            _ => None,
                        };
                        if let Some(kind) = mapped { d.builtin = Some(kind); }
                        // FragDepth is an output the FS stores to,
                        // not a LoadBuiltin input -- flag it so the
                        // store gets routed to `out_depth`.
                        if matches!(b, SpvBuiltIn::FragDepth) {
                            d.frag_depth = true;
                        }
                        if matches!(b, SpvBuiltIn::SampleMask) {
                            d.sample_mask = true;
                        }
                    }
                }
                _ => {}
            }
        }

        // Per SPIR-V §2.16.1, a composite constant decorated `BuiltIn WorkgroupSize`
        // (emitted by glslang for `layout(local_size_*_id = N) in;` in SPIR-V 1.0–1.5)
        // overrides `OpExecutionMode LocalSize` for compute entry points.
        if let Some(constants) = constants {
            for (obj_id, deco) in &decorations {
                if deco.builtin != Some(atrium_spv_ir::BuiltinKind::WorkgroupSize) {
                    continue;
                }
                let Some(sc) = constants.get(*obj_id) else { continue };
                let crate::constants::ConstantKind::Composite(elems) = &sc.kind else {
                    continue;
                };
                if elems.len() != 3 {
                    continue;
                }
                let resolve_lane = |elem_id: Word| -> Option<u32> {
                    let lane = constants.get(elem_id)?;
                    if let crate::constants::ConstantKind::Scalar(
                        atrium_spv_ir::Op::ConstInt { value, .. },
                    ) = &lane.kind
                    {
                        Some(*value as u32)
                    } else {
                        None
                    }
                };
                if let (Some(x), Some(y), Some(z)) =
                    (resolve_lane(elems[0]), resolve_lane(elems[1]), resolve_lane(elems[2]))
                {
                    for (&fn_id, &ep_idx) in &ctx.entry_function_ids {
                        if ctx.entry_points[ep_idx].stage == ShaderStage::Compute {
                            ctx.local_sizes.insert(fn_id, (x, y, z));
                        }
                    }
                }
            }
        }

        // Cross-reference variables with their decorations
        // to populate uniforms / vertex_inputs / varyings.
        // Phase 1 v1 is minimal here — full interface
        // discovery (descriptor-set flattening, struct
        // member walking) lands when the first shader
        // needing it shows up.
        let mut vars_snapshot: Vec<(Word, SpvStorageClass, Word)> = ctx
            .variables
            .iter()
            .map(|(vid, (sc, pt))| (*vid, *sc, *pt))
            .collect();
        // Process Block-decorated Workgroup variables (aliased at offset 0) before
        // non-Block Workgroup variables so disjoint vars never overlap the alias region,
        // and sort by SPIR-V id for deterministic layout across HashMap seeds.
        vars_snapshot.sort_by_key(|(vid, sc, pt)| {
            (
                u8::from(*sc == SpvStorageClass::Workgroup && !block_structs.contains(pt)),
                *vid,
            )
        });
        for (var_id, storage, pointee_id) in &vars_snapshot {
            let deco = decorations.get(var_id);
            let pointee_ty = types.get(*pointee_id).ok().cloned();
            // BuiltIn variables short-circuit: they're handled
            // by `Op::LoadBuiltin` at function translation, no
            // memory-binding interface entry needed.
            if let Some(d) = deco {
                // FragDepth output: record the var so the function
                // translator stamps Function::frag_depth_output;
                // the backend routes its store to `out_depth`.
                if d.frag_depth {
                    ctx.frag_depth_var = Some(*var_id);
                    continue;
                }
                if d.sample_mask && matches!(storage, SpvStorageClass::Output) {
                    ctx.sample_mask_var = Some(*var_id);
                    continue;
                }
                if let Some(kind) = d.builtin {
                    ctx.builtin_vars.insert(*var_id, kind);
                    continue;
                }
            }
            if matches!(
                storage,
                SpvStorageClass::Uniform | SpvStorageClass::UniformConstant | SpvStorageClass::StorageBuffer
            ) {
                if let Some(d) = deco {
                    if let (Some(set), Some(binding)) = (d.descriptor_set, d.binding) {
                        if let Some(arr_info) = classify_descriptor_array(
                            module,
                            types,
                            constants,
                            *storage,
                            *pointee_id,
                            set,
                            binding,
                        )? {
                            ctx.descriptor_array_vars.insert(*var_id, arr_info);
                            if matches!(storage, SpvStorageClass::Uniform | SpvStorageClass::UniformConstant) {
                                let elem_ty = types
                                    .get(arr_info.elem_type_id)
                                    .cloned()
                                    .unwrap_or(atrium_spv_ir::Type::Void);
                                ctx.uniforms.push(UniformBinding {
                                    set,
                                    binding,
                                    offset: 0,
                                    ty: elem_ty,
                                    array_len: arr_info.array_len,
                                });
                            }
                            continue;
                        }
                    }
                }
            }
            match storage {
                SpvStorageClass::Uniform | SpvStorageClass::UniformConstant => {
                    if let Some(d) = deco {
                        if let (Some(set), Some(binding)) =
                            (d.descriptor_set, d.binding)
                        {
                            // UBO pointees are typically
                            // OpTypeStruct (no IR Type);
                            // record the binding anyway
                            // with Void as a placeholder.
                            // Member-level reads land via
                            // OpAccessChain, which carries
                            // the resolved leaf type.
                            let ty = pointee_ty.clone()
                                .unwrap_or(atrium_spv_ir::Type::Void);
                            ctx.uniforms.push(UniformBinding {
                                set, binding, offset: 0, ty, array_len: None,
                            });
                            ctx.var_binding.insert(*var_id, (set, binding));
                            if *storage == SpvStorageClass::Uniform {
                                ctx.uniform_buffer_vars.insert(*var_id);
                            }
                        }
                    }
                }
                SpvStorageClass::Input => {
                    if let Some(d) = deco {
                        // The varying block's layout sizes only scalars,
                        // vectors and matrices; anything else would be read
                        // or written past what the block holds.
                        if d.location.is_some() && pointee_ty.is_none() {
                            return Err(FrontendError::Unsupported(format!(
                                "Location {} input of a type with no varying layout \
                                 (an array or a struct)", d.location.unwrap_or(0))));
                        }
                        if let (Some(location), Some(ty)) = (d.location, pointee_ty.clone()) {
                            // For phase 1 v1 we treat any
                            // Input variable as a vertex
                            // attribute (the only stage
                            // that uses Input today).
                            ctx.vertex_inputs.push(VertexInput {
                                location, offset: 0, ty,
                                flat: d.flat,
                                noperspective: d.noperspective,
                            });
                            // Stash (var_id, location, byte_size)
                            // so we can compute byte offsets in
                            // Location order after the walk.
                            // Same shape as the Output branch
                            // does for varyings.
                            let sz = ir_type_size_bytes_for(
                                &types.types, *pointee_id);
                            input_var_loc_size.push((*var_id, location, sz));
                        }
                    }
                }
                SpvStorageClass::PushConstant => {
                    // SPIR-V mandates exactly one PushConstant
                    // variable per entry point. Record it +
                    // compute the block's total size from
                    // the struct layout (including nested structs
                    // and arrays of PhysicalStorageBuffer pointers).
                    ctx.push_constant_var = Some(*var_id);
                    if let Some(layout) = ctx.struct_layouts.get(pointee_id) {
                        let mut total: u32 = 0;
                        for m in layout {
                            let size = aggregate_type_size_checked(
                                module,
                                types,
                                constants,
                                &ctx.struct_layouts,
                                m.type_id,
                            )
                            .unwrap_or_else(|_| ir_type_size_bytes_for(&types.types, m.type_id));
                            total = total.max(m.byte_offset.saturating_add(size));
                        }
                        ctx.push_constants_size = total;
                    }
                }
                SpvStorageClass::StorageBuffer => {
                    if let Some(d) = deco {
                        if let (Some(set), Some(binding)) =
                            (d.descriptor_set, d.binding)
                        {
                            ctx.var_binding.insert(*var_id, (set, binding));
                            ctx.storage_buffer_vars.insert(*var_id);
                        }
                    }
                }
                SpvStorageClass::Workgroup => {
                    // Explicit-layout `Block`-decorated Workgroup structs
                    // (`VK_KHR_workgroup_memory_explicit_layout`) share the
                    // single workgroup address space at offset 0. Otherwise,
                    // allocate disjoint natural-aligned offsets sequentially.
                    let size = aggregate_type_size_checked(
                        module,
                        types,
                        constants,
                        &ctx.struct_layouts,
                        *pointee_id,
                    )?;
                    if block_structs.contains(pointee_id) {
                        ctx.workgroup_var_offset.insert(*var_id, 0);
                        ctx.workgroup_size = ctx.workgroup_size.max(size);
                    } else {
                        let align = size.min(16).max(4).next_power_of_two();
                        let aligned = ctx
                            .workgroup_size
                            .checked_next_multiple_of(align)
                            .ok_or_else(|| FrontendError::Unsupported(
                                "workgroup storage offset overflow".into(),
                            ))?;
                        ctx.workgroup_var_offset.insert(*var_id, aligned);
                        ctx.workgroup_size = aligned
                            .checked_add(size)
                            .ok_or_else(|| FrontendError::Unsupported(
                                "workgroup storage size overflow".into(),
                            ))?;
                    }
                }
                SpvStorageClass::Output => {
                    if let Some(d) = deco {
                        if d.location.is_some() && pointee_ty.is_none() {
                            return Err(FrontendError::Unsupported(format!(
                                "Location {} output of a type with no varying layout \
                                 (an array or a struct)", d.location.unwrap_or(0))));
                        }
                        if let (Some(location), Some(ty)) = (d.location, pointee_ty.clone()) {
                            ctx.varyings.push(Varying {
                                location, offset: 0, ty,
                            });
                            // Stash (var_id, location, byte_size)
                            // so we can compute byte offsets in
                            // Location order after the walk
                            // completes.  pointee_ty is the
                            // resolved IR Type for the
                            // OpTypePointer's pointee -- use
                            // it directly via the same
                            // ir_type_size_bytes helper that
                            // sizes uniforms / workgroups.
                            let sz = ir_type_size_bytes_for(
                                &types.types,
                                *pointee_id,
                            );
                            output_var_loc_size.push((*var_id, location, sz));
                        }
                    }
                }
                _ => {}
            }
        }

        // Per SPIR-V §2.16.1, a composite constant decorated `BuiltIn WorkgroupSize`
        // (emitted by glslang for `layout(local_size_*_id = N) in;` in SPIR-V 1.0–1.5)
        // overrides `OpExecutionMode LocalSize` for compute entry points.
        if let Some(constants) = constants {
            for (obj_id, deco) in &decorations {
                if deco.builtin != Some(atrium_spv_ir::BuiltinKind::WorkgroupSize) {
                    continue;
                }
                let Some(sc) = constants.get(*obj_id) else { continue };
                let crate::constants::ConstantKind::Composite(elems) = &sc.kind else {
                    continue;
                };
                if elems.len() != 3 {
                    continue;
                }
                let resolve_lane = |elem_id: Word| -> Option<u32> {
                    let lane = constants.get(elem_id)?;
                    if let crate::constants::ConstantKind::Scalar(
                        atrium_spv_ir::Op::ConstInt { value, .. },
                    ) = &lane.kind
                    {
                        Some(*value as u32)
                    } else {
                        None
                    }
                };
                if let (Some(x), Some(y), Some(z)) =
                    (resolve_lane(elems[0]), resolve_lane(elems[1]), resolve_lane(elems[2]))
                {
                    for (&fn_id, &ep_idx) in &ctx.entry_function_ids {
                        if ctx.entry_points[ep_idx].stage == ShaderStage::Compute {
                            ctx.local_sizes.insert(fn_id, (x, y, z));
                        }
                    }
                }
            }
        }

        // Assign byte offsets to Location-decorated VS Output
        // variables in Location order so the backend can
        // route OpStore through them into `out_varyings +
        // offset`.  Matches the FS-side packing the
        // rasterizer's interpolator produces.
        output_var_loc_size.sort_by_key(|(_, loc, _)| *loc);
        // A fragment shader's outputs are colour attachments, not
        // interpolants: Location L is attachment L, at `L * 16` in
        // `out_color` (the host reads slot L there), whatever sizes come
        // before it. A module whose entry points are all fragment shaders
        // takes that layout; the host's `out_color` holds
        // `FS_OUT_COLOR_SLOTS` slots, so an output past it is refused.
        let fragment_only = !ctx.entry_points.is_empty()
            && ctx.entry_points.iter().all(|e| e.stage == ShaderStage::Fragment);
        if fragment_only {
            let limit = atrium_spv_ir::FS_OUT_COLOR_SLOTS * 16;
            let mut end = 0u32;
            for (var_id, loc, sz) in &output_var_loc_size {
                let off = loc.checked_mul(16)
                    .filter(|o| o.checked_add(*sz).is_some_and(|e| e <= limit))
                    .ok_or_else(|| FrontendError::Unsupported(format!(
                        "fragment output at location {loc} ({sz} bytes) is past the \
                         {} colour attachments", atrium_spv_ir::FS_OUT_COLOR_SLOTS)))?;
                ctx.output_varying_byte_offset.insert(*var_id, off);
                for v in ctx.varyings.iter_mut().filter(|v| v.location == *loc) {
                    v.offset = off;
                }
                end = end.max(off + sz);
            }
            ctx.output_varying_total_bytes = end;
        }
        let mut running: u32 = 0;
        for (var_id, loc, sz) in output_var_loc_size.iter().filter(|_| !fragment_only) {
            ctx.output_varying_byte_offset.insert(*var_id, running);
            for v in ctx.varyings.iter_mut().filter(|v| v.location == *loc) {
                v.offset = running;
            }
            running = running.saturating_add(*sz);
        }
        if !fragment_only {
            ctx.output_varying_total_bytes = running;
            // A fragment entry point sharing a module with other stages
            // keeps the packed layout; it must still fit `out_color`.
            if ctx.entry_points.iter().any(|e| e.stage == ShaderStage::Fragment)
                && running > atrium_spv_ir::FS_OUT_COLOR_SLOTS * 16
            {
                return Err(FrontendError::Unsupported(format!(
                    "fragment outputs of {running} bytes do not fit {} colour attachments",
                    atrium_spv_ir::FS_OUT_COLOR_SLOTS)));
            }
        }
        // Same shape for Location-decorated Input vars:
        // sort by Location, assign prefix-sum byte offsets.
        // For VS this maps onto the daemon's
        // `assemble_vertices` output (already packed in
        // shader-location order).  For FS this maps onto
        // the same `out_varyings` packing the VS produced.
        input_var_loc_size.sort_by_key(|(_, loc, _)| *loc);
        let mut running: u32 = 0;
        for (var_id, loc, sz) in &input_var_loc_size {
            ctx.input_varying_byte_offset.insert(*var_id, running);
            for v in ctx.vertex_inputs.iter_mut().filter(|v| v.location == *loc) {
                v.offset = running;
            }
            running = running.saturating_add(*sz);
        }

        Ok(ctx)
    }
}

#[derive(Debug, Default, Clone)]
struct VarDecorations {
    descriptor_set: Option<u32>,
    binding: Option<u32>,
    location: Option<u32>,
    /// `Decoration::BuiltIn <kind>`; only the kinds in
    /// `atrium_spv_ir::BuiltinKind` are recognised, the rest
    /// stay `None` and the variable falls through to the
    /// regular Input/Output path.
    builtin: Option<atrium_spv_ir::BuiltinKind>,
    /// True when the variable is decorated `BuiltIn FragDepth`.
    /// Tracked separately from `builtin` because FragDepth is an
    /// *output* the shader stores to (routed to `out_depth`),
    /// not a `LoadBuiltin` input.
    frag_depth: bool,
    /// True when the variable is decorated `BuiltIn SampleMask`.
    sample_mask: bool,
    /// `Decoration::Flat`.
    flat: bool,
    /// `Decoration::NoPerspective`.
    noperspective: bool,
    /// `Decoration::InputAttachmentIndex`.
    #[allow(dead_code)]
    input_attachment_index: Option<u32>,
}

fn read_execution_model(operands: &[Operand], i: usize) -> Result<ExecutionModel, FrontendError> {
    match operands.get(i) {
        Some(Operand::ExecutionModel(m)) => Ok(*m),
        other => Err(FrontendError::Malformed(format!(
            "expected ExecutionModel at operand {i}, got {other:?}",
        ))),
    }
}

fn read_id_ref(operands: &[Operand], i: usize) -> Result<Word, FrontendError> {
    match operands.get(i) {
        Some(Operand::IdRef(id)) => Ok(*id),
        other => Err(FrontendError::Malformed(format!(
            "expected IdRef at operand {i}, got {other:?}",
        ))),
    }
}

fn read_string(operands: &[Operand], i: usize) -> Result<String, FrontendError> {
    match operands.get(i) {
        Some(Operand::LiteralString(s)) => Ok(s.clone()),
        other => Err(FrontendError::Malformed(format!(
            "expected LiteralString at operand {i}, got {other:?}",
        ))),
    }
}

pub(crate) fn elem_byte_size(e: atrium_spv_ir::VecElement) -> u32 {
    use atrium_spv_ir::VecElement as E;
    match e {
        E::I8 | E::U8 => 1,
        E::I16 | E::U16 | E::F16 => 2,
        E::F32 | E::I32 | E::U32 => 4,
        E::F64 | E::I64 | E::U64 => 8,
    }
}

/// Byte size of a leaf IR type, looked up by SPIR-V id
/// from the TypeContext's type map. Used to compute push-
/// constant block totals from struct-member offsets +
/// trailing-member size. Unknown types return 0.
pub(crate) fn ir_type_size_bytes_for(
    types: &HashMap<Word, atrium_spv_ir::Type>,
    id: Word,
) -> u32 {
    use atrium_spv_ir::Type;
    match types.get(&id) {
        Some(Type::I8) | Some(Type::U8) => 1,
        Some(Type::I16) | Some(Type::U16) | Some(Type::F16) => 2,
        Some(Type::Bool)
        | Some(Type::I32) | Some(Type::U32) | Some(Type::F32) => 4,
        Some(Type::I64)
        | Some(Type::U64)
        | Some(Type::F64)
        | Some(Type::Pointer(atrium_spv_ir::StorageClass::PhysicalStorageBuffer, _)) => 8,
        Some(Type::Vec2(e)) => 2 * elem_byte_size(*e),
        Some(Type::Vec3(e)) => 3 * elem_byte_size(*e),
        Some(Type::Vec4(e)) => 4 * elem_byte_size(*e),
        Some(t) if t.matrix_shape().is_some() => {
            let (cols, rows, e) = t.matrix_shape().unwrap();
            u32::from(cols) * u32::from(rows) * elem_byte_size(e)
        }
        _ => 0,
    }
}

/// Look up an `OpConstant`'s integer literal value by its
/// result id.  Scans `module.types_global_values` (constants
/// and types share that section).  Returns `None` for
/// non-integer or non-constant ids.
fn constant_u32_value(module: &Module, id: Word) -> Option<u32> {
    for inst in &module.types_global_values {
        if inst.class.opcode != SpvOp::Constant { continue; }
        if inst.result_id != Some(id) { continue; }
        // OpConstant operand 0 is the literal value.
        return match inst.operands.first() {
            Some(Operand::LiteralBit32(v)) => Some(*v),
            Some(Operand::LiteralBit64(v)) => u32::try_from(*v).ok(),
            _ => None,
        };
    }
    None
}

const MAX_AGGREGATE_TYPE_DEPTH: u32 = 32;

pub(crate) fn aggregate_type_size_checked(
    module: &Module,
    types: &TypeContext,
    constants: Option<&crate::constants::ConstantContext>,
    struct_layouts: &HashMap<Word, Vec<StructMember>>,
    type_id: Word,
) -> Result<u32, FrontendError> {
    let mut visiting = Vec::new();
    aggregate_type_size_inner(
        module,
        types,
        constants,
        struct_layouts,
        type_id,
        &mut visiting,
        0,
    )
}

fn aggregate_type_size_inner(
    module: &Module,
    types: &TypeContext,
    constants: Option<&crate::constants::ConstantContext>,
    struct_layouts: &HashMap<Word, Vec<StructMember>>,
    type_id: Word,
    visiting: &mut Vec<Word>,
    depth: u32,
) -> Result<u32, FrontendError> {
    if depth >= MAX_AGGREGATE_TYPE_DEPTH || visiting.contains(&type_id) {
        return Err(FrontendError::Malformed(format!(
            "cyclic or excessively nested aggregate type {type_id}"
        )));
    }
    // Scalar / vector fast path.
    let leaf = ir_type_size_bytes_for(&types.types, type_id);
    if leaf > 0 { return Ok(leaf); }
    visiting.push(type_id);
    let res = (|| {
        // Aggregate: consult the raw OpType* instruction.
        let raw = match types.get_raw(type_id) { Ok(r) => r, Err(_) => return Ok(0) };
        match raw.class.opcode {
            SpvOp::TypeArray => {
                // operands: [element_type_id, length_const_id]
                let elem = match raw.operands.first() {
                    Some(Operand::IdRef(id)) => *id,
                    _ => return Ok(0),
                };
                let len_id = match raw.operands.get(1) {
                    Some(Operand::IdRef(id)) => *id,
                    _ => return Ok(0),
                };
                let count = constants
                    .and_then(|c| c.get(len_id))
                    .and_then(|c| match &c.kind {
                        crate::constants::ConstantKind::Scalar(atrium_spv_ir::Op::ConstInt {
                            value,
                            ..
                        }) => u32::try_from(*value).ok(),
                        _ => None,
                    })
                    .or_else(|| constant_u32_value(module, len_id))
                    .unwrap_or(0);
                let elem_sz = aggregate_type_size_inner(
                    module,
                    types,
                    constants,
                    struct_layouts,
                    elem,
                    visiting,
                    depth + 1,
                )?;
                let stride = types.array_stride(type_id).unwrap_or(elem_sz).max(elem_sz);
                stride.checked_mul(count).ok_or_else(|| {
                    FrontendError::Unsupported("aggregate array size overflow".into())
                })
            }
            SpvOp::TypeMatrix => {
                // operands: [column_type_id, column_count]
                let col = match raw.operands.first() {
                    Some(Operand::IdRef(id)) => *id,
                    _ => return Ok(0),
                };
                let count = match raw.operands.get(1) {
                    Some(Operand::LiteralBit32(c)) => *c,
                    _ => return Ok(0),
                };
                let col_sz = aggregate_type_size_inner(
                    module,
                    types,
                    constants,
                    struct_layouts,
                    col,
                    visiting,
                    depth + 1,
                )?;
                col_sz.checked_mul(count).ok_or_else(|| {
                    FrontendError::Unsupported("aggregate matrix size overflow".into())
                })
            }
            SpvOp::TypeStruct => {
                if let Some(members) = struct_layouts.get(&type_id) {
                    let mut total = 0u32;
                    for m in members {
                        let msz = if let (Some(stride), Some((cols, rows, _))) = (
                            m.matrix_stride,
                            types.types.get(&m.type_id).and_then(|t| t.matrix_shape()),
                        ) {
                            let major = if m.row_major { u32::from(rows) } else { u32::from(cols) };
                            stride.checked_mul(major).ok_or_else(|| {
                                FrontendError::Unsupported(
                                    "aggregate struct matrix size overflow".into(),
                                )
                            })?
                        } else {
                            aggregate_type_size_inner(
                                module,
                                types,
                                constants,
                                struct_layouts,
                                m.type_id,
                                visiting,
                                depth + 1,
                            )?
                        };
                        let end = m.byte_offset.checked_add(msz).ok_or_else(|| {
                            FrontendError::Unsupported(
                                "aggregate struct member offset overflow".into(),
                            )
                        })?;
                        total = total.max(end);
                    }
                    return Ok(total);
                }
                let mut total = 0u32;
                for op in &raw.operands {
                    if let Operand::IdRef(member_ty) = op {
                        let msz = aggregate_type_size_inner(
                            module,
                            types,
                            constants,
                            struct_layouts,
                            *member_ty,
                            visiting,
                            depth + 1,
                        )?;
                        let align = msz.clamp(1, 16).next_power_of_two();
                        total = total
                            .checked_next_multiple_of(align)
                            .and_then(|t| t.checked_add(msz))
                            .ok_or_else(|| {
                                FrontendError::Unsupported("aggregate struct size overflow".into())
                            })?;
                    }
                }
                Ok(total)
            }
            _ => Ok(0),
        }
    })();
    visiting.pop();
    res
}

/// Recursively compute the byte size of an arbitrary SPIR-V
/// type for workgroup-storage layout.  Returns 0 on unsized / cyclic /
/// overflowing types.
#[allow(dead_code)]
pub(crate) fn aggregate_type_size(
    module: &Module,
    types: &TypeContext,
    type_id: Word,
) -> u32 {
    let empty = HashMap::new();
    aggregate_type_size_checked(module, types, None, &empty, type_id).unwrap_or(0)
}

/// Canonical byte offsets of the stage built-ins inside an output
/// block such as glslang's `gl_PerVertex`, when
/// [`crate::Options::builtin_blocks`] is on: Position at 0 (vec4),
/// PointSize at 16, ClipDistance at 32 (up to 8 floats), CullDistance
/// at 64 (up to 8 floats). The offsets do not depend on member order,
/// so a GPU backend can tell the built-ins apart by offset alone.
pub const BUILTIN_BLOCK_POSITION: u32 = 0;
/// See [`BUILTIN_BLOCK_POSITION`].
pub const BUILTIN_BLOCK_POINT_SIZE: u32 = 16;
/// See [`BUILTIN_BLOCK_POSITION`].
pub const BUILTIN_BLOCK_CLIP_DISTANCE: u32 = 32;
/// See [`BUILTIN_BLOCK_POSITION`].
pub const BUILTIN_BLOCK_CULL_DISTANCE: u32 = 64;
/// Size of a built-in block laid out by [`BUILTIN_BLOCK_POSITION`]'s rule.
pub const BUILTIN_BLOCK_BYTES: u32 = 96;

impl InterfaceContext {
    /// Give structs whose members are all `BuiltIn`-decorated (and carry
    /// no `Offset`) the canonical layout of [`BUILTIN_BLOCK_POSITION`], so
    /// `OpAccessChain` into `gl_PerVertex` resolves. Off by default: the
    /// CPU tiers map a vertex output to a 16-byte position slot only.
    pub(crate) fn synthesize_builtin_blocks(&mut self, module: &Module) {
        use rspirv::spirv::BuiltIn as Bi;
        let mut members: HashMap<(Word, u32), Bi> = HashMap::new();
        for inst in &module.annotations {
            if inst.class.opcode != SpvOp::MemberDecorate { continue; }
            let (Some(Operand::IdRef(st)), Some(Operand::LiteralBit32(i)), Some(Operand::Decoration(Decoration::BuiltIn)), Some(Operand::BuiltIn(b))) =
                (inst.operands.first(), inst.operands.get(1), inst.operands.get(2), inst.operands.get(3)) else { continue };
            members.insert((*st, *i), *b);
        }
        for inst in &module.types_global_values {
            if inst.class.opcode != SpvOp::TypeStruct { continue; }
            let Some(id) = inst.result_id else { continue };
            if self.struct_layouts.contains_key(&id) { continue; }
            let mut layout = vec![];
            for (i, op) in inst.operands.iter().enumerate() {
                let Operand::IdRef(ty) = op else { layout.clear(); break };
                let off = match members.get(&(id, i as u32)) {
                    Some(Bi::Position) => BUILTIN_BLOCK_POSITION,
                    Some(Bi::PointSize) => BUILTIN_BLOCK_POINT_SIZE,
                    Some(Bi::ClipDistance) => BUILTIN_BLOCK_CLIP_DISTANCE,
                    Some(Bi::CullDistance) => BUILTIN_BLOCK_CULL_DISTANCE,
                    _ => { layout.clear(); break }
                };
                layout.push(StructMember { byte_offset: off, type_id: *ty, matrix_stride: None, row_major: false });
            }
            if !layout.is_empty() {
                self.struct_layouts.insert(id, layout);
            }
        }
    }
}

fn classify_descriptor_array(
    module: &Module,
    types: &TypeContext,
    constants: Option<&crate::constants::ConstantContext>,
    storage: SpvStorageClass,
    pointee_id: Word,
    set: u32,
    binding: u32,
) -> Result<Option<DescriptorArrayInfo>, FrontendError> {
    let Ok(raw) = types.get_raw(pointee_id) else {
        return Ok(None);
    };
    let (elem_type_id, array_len) = match raw.class.opcode {
        SpvOp::TypeArray => {
            let elem = read_id_ref(&raw.operands, 0)?;
            let len_id = read_id_ref(&raw.operands, 1)?;
            let len = constants
                .and_then(|c| c.get(len_id))
                .and_then(|c| match &c.kind {
                    crate::constants::ConstantKind::Scalar(atrium_spv_ir::Op::ConstInt { value, .. }) => {
                        u32::try_from(*value).ok()
                    }
                    _ => None,
                })
                .or_else(|| constant_u32_value(module, len_id))
                .ok_or_else(|| {
                    FrontendError::Unsupported(format!(
                        "descriptor array {pointee_id} length id {len_id} is not a constant u32"
                    ))
                })?;
            if len == 0 {
                return Err(FrontendError::Malformed(format!(
                    "descriptor array {pointee_id} has zero length"
                )));
            }
            (elem, Some(len))
        }
        SpvOp::TypeRuntimeArray => {
            let elem = read_id_ref(&raw.operands, 0)?;
            (elem, None)
        }
        _ => return Ok(None),
    };
    let Ok(elem_raw) = types.get_raw(elem_type_id) else {
        return Ok(None);
    };
    let kind = match storage {
        SpvStorageClass::StorageBuffer | SpvStorageClass::Uniform => {
            if elem_raw.class.opcode == SpvOp::TypeStruct {
                DescriptorArrayKind::Buffer
            } else {
                return Ok(None);
            }
        }
        SpvStorageClass::UniformConstant => match elem_raw.class.opcode {
            SpvOp::TypeSampledImage => {
                if matches!(
                    types.get(elem_type_id),
                    Ok(atrium_spv_ir::Type::SampledImage(
                        atrium_spv_ir::ImageDimensionality::Buffer
                    ))
                ) {
                    DescriptorArrayKind::SampledImage
                } else {
                    DescriptorArrayKind::CombinedImageSampler
                }
            }
            SpvOp::TypeSampler => DescriptorArrayKind::Sampler,
            SpvOp::TypeAccelerationStructureKHR => DescriptorArrayKind::AccelerationStructure,
            SpvOp::TypeImage => {
                let sampled = match elem_raw.operands.get(5) {
                    Some(Operand::LiteralBit32(v)) => *v,
                    other => {
                        return Err(FrontendError::Malformed(format!(
                            "TypeImage missing or non-literal Sampled operand: {other:?}"
                        )));
                    }
                };
                match sampled {
                    1 => DescriptorArrayKind::SampledImage,
                    2 => DescriptorArrayKind::StorageImage,
                    other => {
                        return Err(FrontendError::Unsupported(format!(
                            "descriptor array of OpTypeImage with Sampled={other} not supported"
                        )));
                    }
                }
            }
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    Ok(Some(DescriptorArrayInfo {
        set,
        binding,
        kind,
        array_len,
        elem_type_id,
    }))
}

fn translate_stage(m: ExecutionModel) -> Result<ShaderStage, FrontendError> {
    match m {
        ExecutionModel::Vertex   => Ok(ShaderStage::Vertex),
        ExecutionModel::Fragment => Ok(ShaderStage::Fragment),
        ExecutionModel::GLCompute => Ok(ShaderStage::Compute),
        ExecutionModel::RayGenerationKHR => Ok(ShaderStage::RayGeneration),
        ExecutionModel::ClosestHitKHR => Ok(ShaderStage::ClosestHit),
        ExecutionModel::MissKHR => Ok(ShaderStage::Miss),
        ExecutionModel::AnyHitKHR => Ok(ShaderStage::AnyHit),
        ExecutionModel::IntersectionKHR => Ok(ShaderStage::Intersection),
        ExecutionModel::CallableKHR => Ok(ShaderStage::Callable),
        other => Err(FrontendError::Unsupported(format!(
            "execution model {other:?} not supported",
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel};

    #[test]
    fn builtin_workgroup_size_spec_constant_composite_sets_local_size() {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.memory_model(rspirv::spirv::AddressingModel::Logical, rspirv::spirv::MemoryModel::GLSL450);
        let void_ty = b.type_void();
        let u32_ty = b.type_int(32, 0);
        let v3_ty = b.type_vector(u32_ty, 3);
        let sx = b.spec_constant_bit32(u32_ty, 1);
        let sy = b.spec_constant_bit32(u32_ty, 1);
        let sz = b.spec_constant_bit32(u32_ty, 1);
        b.decorate(sx, Decoration::SpecId, [Operand::LiteralBit32(0)]);
        b.decorate(sy, Decoration::SpecId, [Operand::LiteralBit32(1)]);
        b.decorate(sz, Decoration::SpecId, [Operand::LiteralBit32(2)]);
        let wg = b.spec_constant_composite(v3_ty, [sx, sy, sz]);
        b.decorate(wg, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorkgroupSize)]);
        let fn_ty = b.type_function(void_ty, vec![]);
        let f = b.begin_function(void_ty, None, rspirv::spirv::FunctionControl::NONE, fn_ty).unwrap();
        let _ = b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, f, "main", &[] as &[Word]);
        b.execution_mode(f, ExecutionMode::LocalSize, [1, 1, 1]);

        let spv: Vec<u8> = b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect();
        let mut overrides = HashMap::new();
        overrides.insert(0u32, 64u32);
        let m = crate::translate_with_spec_overrides(&spv, &overrides).unwrap();
        assert_eq!(m.functions[0].local_size, Some((64, 1, 1)));
    }

    #[test]
    fn explicit_workgroup_block_vars_alias_at_zero_with_explicit_offsets() {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.capability(Capability::Int8);
        b.capability(Capability::WorkgroupMemoryExplicitLayoutKHR);
        b.capability(Capability::WorkgroupMemoryExplicitLayout8BitAccessKHR);
        b.memory_model(
            rspirv::spirv::AddressingModel::Logical,
            rspirv::spirv::MemoryModel::GLSL450,
        );
        let void_ty = b.type_void();
        let u8_ty = b.type_int(8, 0);
        let u32_ty = b.type_int(32, 0);
        let f32_ty = b.type_float(32, None);
        let vec3_ty = b.type_vector(f32_ty, 3);
        let mat2x3_ty = b.type_matrix(vec3_ty, 2);

        let st_a = b.type_struct([u8_ty, vec3_ty, f32_ty]);
        b.decorate(st_a, Decoration::Block, []);
        b.member_decorate(st_a, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        b.member_decorate(st_a, 1, Decoration::Offset, [Operand::LiteralBit32(4)]);
        b.member_decorate(st_a, 2, Decoration::Offset, [Operand::LiteralBit32(20)]);

        let st_b = b.type_struct([u32_ty, mat2x3_ty]);
        b.decorate(st_b, Decoration::Block, []);
        b.member_decorate(st_b, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        b.member_decorate(st_b, 1, Decoration::Offset, [Operand::LiteralBit32(16)]);
        b.member_decorate(st_b, 1, Decoration::ColMajor, []);
        b.member_decorate(st_b, 1, Decoration::MatrixStride, [Operand::LiteralBit32(16)]);

        let p_a = b.type_pointer(None, rspirv::spirv::StorageClass::Workgroup, st_a);
        let p_b = b.type_pointer(None, rspirv::spirv::StorageClass::Workgroup, st_b);
        let va = b.variable(p_a, None, rspirv::spirv::StorageClass::Workgroup, None);
        let vb = b.variable(p_b, None, rspirv::spirv::StorageClass::Workgroup, None);

        let p_plain = b.type_pointer(None, rspirv::spirv::StorageClass::Workgroup, u32_ty);
        let vplain = b.variable(p_plain, None, rspirv::spirv::StorageClass::Workgroup, None);

        let zero_i = b.constant_bit32(u32_ty, 0);
        let two_i = b.constant_bit32(u32_ty, 2);
        let p_f32_wg = b.type_pointer(None, rspirv::spirv::StorageClass::Workgroup, f32_ty);
        let p_u32_wg = b.type_pointer(None, rspirv::spirv::StorageClass::Workgroup, u32_ty);

        let fn_ty = b.type_function(void_ty, vec![]);
        let f = b
            .begin_function(void_ty, None, rspirv::spirv::FunctionControl::NONE, fn_ty)
            .unwrap();
        let _ = b.begin_block(None).unwrap();
        let ptr_a = b.access_chain(p_f32_wg, None, va, [two_i]).unwrap();
        let val_a = b.load(f32_ty, None, ptr_a, None, []).unwrap();
        let ptr_b = b.access_chain(p_u32_wg, None, vb, [zero_i]).unwrap();
        let val_b = b.load(u32_ty, None, ptr_b, None, []).unwrap();
        b.store(vplain, val_b, None, []).unwrap();
        let _ = val_a;
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, f, "main", &[va, vb, vplain]);
        b.execution_mode(f, ExecutionMode::LocalSize, [1, 1, 1]);

        let spv: Vec<u8> = b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect();
        let m = crate::translate(&spv).unwrap();
        let func = &m.functions[0];
        // Both Block structs alias at offset 0 (max(24, 16 + 2*16) = 48 bytes),
        // while the plain non-Block variable is placed after them at byte offset 48.
        let mut offs: Vec<u32> = func.workgroup_var_offset.values().copied().collect();
        offs.sort_unstable();
        assert_eq!(offs, vec![0, 0, 48]);
        assert_eq!(func.workgroup_size, 52);
    }
}
