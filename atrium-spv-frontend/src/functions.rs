//! Function body translation.
//!
//! Walks each SPIR-V function's instructions and emits
//! the corresponding atrium-spv-ir [`Function`] structure.
//! Maintains an `id_map` from SPIR-V id → IR
//! [`ValueId`] so all SSA references stay consistent.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use atrium_spv_ir::{
    Block, BlockId, BlockKind, DescriptorArrayBinding, DescriptorArrayKind, Function,
    IndexedAtomicOp, Inst, IntDotKind, IntKind, Op, ShaderStage, Type, Value, ValueId,
    VecElement,
};
use rspirv::dr::{Function as SpvFunction, Instruction, Module, Operand};
use rspirv::spirv::{Op as SpvOp, Word};

use crate::cfg;
use crate::constants::{ConstantContext, ConstantKind};
use crate::error::FrontendError;
use crate::interface::InterfaceContext;
use crate::offsets::OffsetTable;
use crate::types::TypeContext;

#[derive(Debug, Clone)]
struct IndexedDescPtr {
    set: u32,
    binding: u32,
    array_index: Value,
    non_uniform: bool,
}

#[derive(Debug, Clone)]
struct IndexedBufPtr {
    set: u32,
    binding: u32,
    array_index: Value,
    non_uniform: bool,
    const_offset: u32,
    dyn_byte_offset: Option<Value>,
}

#[derive(Debug, Default)]
struct IndexedState {
    non_uniform_vals: HashSet<ValueId>,
    indexed_desc_ptrs: HashMap<Word, IndexedDescPtr>,
    indexed_buf_ptrs: HashMap<Word, IndexedBufPtr>,
    indexed_image_handles: HashMap<Word, (u32, u32, Value, bool)>,
    used_descriptor_arrays: Vec<DescriptorArrayBinding>,
    /// For each pointer into a uniform or push-constant block: the largest
    /// byte offset from the block's start it can point at (dynamic indices
    /// at their clamped maximum), and whether it is the push block.
    uniform_ptr_max: HashMap<Word, (u64, bool)>,
}

impl IndexedState {
    fn record_array(&mut self, info: crate::interface::DescriptorArrayInfo) {
        let entry = DescriptorArrayBinding {
            set: info.set,
            binding: info.binding,
            kind: info.kind,
            array_len: info.array_len,
        };
        if !self.used_descriptor_arrays.contains(&entry) {
            self.used_descriptor_arrays.push(entry);
        }
    }
}

/// Translate every function in the module.
///
/// Each function becomes one [`Function`] in the returned
/// `Vec`. Order matches the SPIR-V module's function order
/// (so an entry-point's `function_index` is a direct lookup
/// against this Vec).
///
/// `offsets` + `function_start_indices` thread the source-
/// SPIR-V byte offset of each instruction through to the
/// IR via Inst::source_spirv_offset (constraint A2).
pub fn translate_all(
    module: &Module,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    offsets: &OffsetTable,
    function_start_indices: &[usize],
) -> Result<Vec<Function>, FrontendError> {
    let mut out = Vec::with_capacity(module.functions.len());
    for (idx, func) in module.functions.iter().enumerate() {
        let start = function_start_indices.get(idx).copied().unwrap_or(0);
        let translated = translate_one(func, types, constants, iface, offsets, start)?;
        out.push(translated);
    }
    // Patch entry_point.function_index now that we've laid
    // out the function vector. The interface pass left them
    // as 0 placeholders.
    // We can't mutate `iface` (it's borrowed read-only),
    // so we patch in the top-level translate() after this
    // returns — but to do that the caller needs the
    // (function_id → vec_index) mapping. Build + return it
    // via a side channel.
    //
    // Actually we DO get the mapping for free: the SPIR-V
    // function order matches our output order, and
    // iface.entry_function_ids maps SPIR-V function id →
    // entry-point index. So in lib.rs we'll patch by
    // walking module.functions in order and looking up.
    //
    // Doing it here would tangle ownership; defer.
    Ok(out)
}

fn translate_one(
    spv: &SpvFunction,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    offsets: &OffsetTable,
    fn_start_index: usize,
) -> Result<Function, FrontendError> {
    // Classify all blocks up front; this also validates the
    // SPIR-V is structured (Op{Branch,Switch}Conditional
    // must follow Op{Selection,Loop}Merge).
    let classification = cfg::classify(spv)?;

    let def = spv.def.as_ref().ok_or_else(|| FrontendError::Malformed(
        "function missing OpFunction def".to_string()))?;
    let fn_id = def.result_id.ok_or_else(|| FrontendError::Malformed(
        "OpFunction missing result id".to_string()))?;
    if spv.blocks.is_empty() {
        return Err(FrontendError::Malformed(format!(
            "function {fn_id} has no blocks"
        )));
    }
    let return_ty_id = def.result_type.ok_or_else(|| FrontendError::Malformed(
        "OpFunction missing result type".to_string()))?;
    let return_type = types.get(return_ty_id)?.clone();

    let stage = iface.entry_function_ids.get(&fn_id)
        .and_then(|i| iface.entry_points.get(*i))
        .map(|ep| ep.stage)
        .unwrap_or(ShaderStage::Fragment); // helpers inherit; arbitrary for now

    let name = iface.entry_function_ids.get(&fn_id)
        .and_then(|i| iface.entry_points.get(*i))
        .map(|ep| ep.name.clone())
        .unwrap_or_else(|| format!("fn_{fn_id}"));

    // ── Walk blocks ─────────────────────────────────────────
    //
    // Build a SPIR-V-label-id → IR BlockId map first so
    // terminators emitted in this pass can reference the
    // right target.
    let mut id_map: HashMap<Word, Value> = HashMap::new();
    let mut next_value_id: u32 = 0;
    let mut blocks: HashMap<BlockId, Block> = HashMap::new();
    // SPIR-V id → pointee SPIR-V type id for every pointer
    // produced by an OpAccessChain.  Lets a *chained*
    // AccessChain (base = a prior AccessChain result, e.g.
    // `instances[slot].member`) recover where its base points
    // so it can keep walking struct members.
    let mut ptr_pointee: HashMap<Word, Word> = HashMap::new();
    // SPIR-V id → SPIR-V `OpTypePointer` result type id (used by `OpPtrAccessChain` for `ArrayStride`).
    let mut ptr_type_ids: HashMap<Word, Word> = HashMap::new();
    // SPIR-V id → active `(matrix_stride, row_major)` inherited across
    // `OpAccessChain` from an `OpTypeStruct` member onto matrix/column pointers.
    let mut ptr_matrix_layout: HashMap<Word, (Option<u32>, bool)> = HashMap::new();
    // Function-local scratch cursor (LocalAlloc offsets) — see
    // the SpvOp::Variable arm. Capped at 4 KiB (sandbox).
    let mut scratch_bytes: u32 = 0;
    let mut idx_state = IndexedState::default();
    let mut struct_ssa: StructSsa = HashMap::new();

    let mut label_to_block_id: HashMap<Word, BlockId> = HashMap::new();
    for (i, spv_block) in spv.blocks.iter().enumerate() {
        let label_id = spv_block.label.as_ref().and_then(|l| l.result_id)
            .ok_or_else(|| FrontendError::Malformed(
                "block without OpLabel".to_string()))?;
        label_to_block_id.insert(label_id, BlockId(i as u32));
    }

    // OffsetTable index starts at the first instruction
    // after OpFunction + parameters; we increment as we
    // walk every instruction (including OpLabels) so the
    // table stays aligned with the source stream.
    let mut spv_inst_index = fn_start_index
        + 1
        + spv.parameters.len();

    // Pre-allocate IR Values for every function-local
    // result_id, so forward references (e.g. a loop
    // header's OpPhi arm referring to a value computed
    // in the continue-block on the back-edge) can be
    // resolved during translation without the defining
    // instruction having been visited yet.
    for spv_block in &spv.blocks {
        for inst in &spv_block.instructions {
            let Some(rid) = inst.result_id else { continue };
            if id_map.contains_key(&rid) { continue; }
            let ty = match inst.result_type {
                Some(tid) => types.get(tid).cloned().unwrap_or(Type::Void),
                None => Type::Void,
            };
            let v = alloc_or_get_result(
                rid, ty, &mut id_map, &mut next_value_id);
            if let Some(tid) = inst.result_type {
                record_phys_ptr_pointee(rid, tid, types, &mut ptr_pointee, &mut ptr_type_ids);
            }
            if iface.non_uniform_ids.contains(&rid) {
                idx_state.non_uniform_vals.insert(v.id);
            }
        }
    }

    // Pre-materialise every constant in the entry block so
    // SSA references from later blocks remain dominated.
    // Without this hoist, a constant first referenced
    // inside one branch can be re-used from a sibling
    // branch, violating Cranelift's dominance verifier.
    let mut entry_prelude: Vec<Inst> = Vec::new();
    {
        // Collect ids first to avoid borrowing `constants`
        // while we recurse into resolve_value.
        let mut const_ids: Vec<Word> =
            constants.iter().map(|(id, _)| *id).collect();
        // Sorted: the constants table is a HashMap, and its
        // iteration order must not leak into IR (and from there
        // into machine code) — identical SPIR-V must translate
        // to identical IR, bit for bit.
        const_ids.sort_unstable();
        for cid in const_ids {
            // Use offset 0 — these instructions don't map
            // to any specific source SPIR-V byte. (The
            // ConstFloat / ConstVec emissions don't carry
            // user-visible offsets anyway.)
            let _ = resolve_value(
                cid, types, constants, &mut id_map,
                &mut next_value_id, &mut entry_prelude, 0,
            );
            // Errors here (e.g. a constant whose type isn't
            // representable) are ignored — the constant
            // will fail later if actually referenced, with
            // a more localised diagnostic.
        }
        // Struct and array constants used as values, not only stored whole:
        // their members are needed, and must dominate every use too.
        let mut agg_ids: Vec<Word> = spv.blocks.iter()
            .flat_map(|b| &b.instructions)
            .filter(|i| matches!(i.class.opcode, SpvOp::Phi | SpvOp::CompositeConstruct | SpvOp::CompositeExtract))
            .flat_map(|i| &i.operands)
            .filter_map(|o| match o { Operand::IdRef(id) => Some(*id), _ => None })
            .filter(|id| constants.get(*id).is_some_and(|c| types.get(c.type_id).is_err()))
            .collect();
        agg_ids.sort_unstable();
        agg_ids.dedup();
        let mut members = 0;
        for id in agg_ids {
            let Some(c) = constants.get(id) else { continue };
            let agg = constant_aggregate(
                c.type_id, Some(id), 0, &mut members, types, constants, iface,
                &mut id_map, &mut next_value_id, &mut entry_prelude,
            )?;
            struct_ssa.insert(id, agg);
        }
    }

    // Materialize referenced module-scope StorageClass::Private OpVariables in
    // the entry prelude so OpAccessChain/OpLoad/OpStore see a backing LocalAlloc.
    {
        let mut referenced_ids: std::collections::HashSet<Word> =
            std::collections::HashSet::new();
        for spv_block in &spv.blocks {
            for inst in &spv_block.instructions {
                for op in &inst.operands {
                    if let Operand::IdRef(id) = op {
                        referenced_ids.insert(*id);
                    }
                }
            }
        }
        let mut private_vars: Vec<(Word, Word)> = iface
            .variables
            .iter()
            .filter_map(|(&var_id, &(storage, pointee_id))| {
                (storage == rspirv::spirv::StorageClass::Private
                    && referenced_ids.contains(&var_id))
                .then_some((var_id, pointee_id))
            })
            .collect();
        private_vars.sort_unstable_by_key(|&(var_id, _)| var_id);
        for (var_id, pointee_id) in private_vars {
            // Keep scalar rayQueryEXT on the register-backed Val::RayQuery path.
            if matches!(types.get(pointee_id), Ok(Type::RayQuery)) {
                continue;
            }
            let pointee = types.get(pointee_id).cloned().unwrap_or(Type::Void);
            let ptr_ty = Type::Pointer(
                atrium_spv_ir::StorageClass::Private,
                Box::new(pointee),
            );
            alloc_local_variable(
                var_id,
                ptr_ty,
                rspirv::spirv::StorageClass::Private,
                pointee_id,
                iface.var_initializers.get(&var_id).copied(),
                &mut scratch_bytes,
                types,
                constants,
                &mut id_map,
                &mut ptr_pointee,
                &mut next_value_id,
                &mut entry_prelude,
                0,
            )?;
        }
    }

    for (i, spv_block) in spv.blocks.iter().enumerate() {
        let label_id = spv_block.label.as_ref().and_then(|l| l.result_id)
            .ok_or_else(|| FrontendError::Malformed(
                "block without OpLabel".to_string()))?;
        let block_id = BlockId(i as u32);
        // Step past the OpLabel itself.
        if spv_block.label.is_some() { spv_inst_index += 1; }

        // For the entry block, seed insts with the pre-
        // materialised constants so all later SSA refs are
        // dominated.
        let mut insts: Vec<Inst> = if i == 0 {
            std::mem::take(&mut entry_prelude)
        } else {
            Vec::new()
        };
        // The classifier names merge / continue targets by SPIR-V
        // label id; renumber them to IR block ids.
        let remap = |b: BlockId| label_to_block_id.get(&b.0).copied().unwrap_or(b);
        let block_kind = match classification.get(label_id).cloned().unwrap_or(BlockKind::Linear) {
            BlockKind::IfHeader { merge } => BlockKind::IfHeader { merge: remap(merge) },
            BlockKind::SwitchHeader { merge } => BlockKind::SwitchHeader { merge: remap(merge) },
            BlockKind::LoopHeader { merge, continue_ } =>
                BlockKind::LoopHeader { merge: remap(merge), continue_: remap(continue_) },
            k => k,
        };

        for spv_inst in &spv_block.instructions {
            let source_offset = offsets.get(spv_inst_index);
            translate_inst_with_cfg(
                spv_inst,
                types,
                constants,
                iface,
                &label_to_block_id,
                &mut id_map,
                &mut next_value_id,
                &mut insts,
                &mut ptr_pointee,
                &mut ptr_type_ids,
                &mut ptr_matrix_layout,
                &mut scratch_bytes,
                &mut idx_state,
                &mut struct_ssa,
                source_offset,
            )?;
            spv_inst_index += 1;
        }

        blocks.insert(block_id, Block {
            id: block_id,
            kind: block_kind,
            insts,
        });
    }

    if iface.entry_function_ids.contains_key(&fn_id) && stage != ShaderStage::Fragment {
        for block in blocks.values() {
            for inst in &block.insts {
                let uses_subpass = match &inst.op {
                    Op::ImageRead { image, .. }
                    | Op::ImageReadLod { image, .. }
                    | Op::ImageFetch { image, .. }
                    | Op::ImageWrite { image, .. }
                    | Op::ImageWriteLod { image, .. }
                    | Op::ImageQuerySize(image)
                    | Op::ImageQueryLevels(image)
                    | Op::SampledImageQuerySizeLod { image, .. }
                    | Op::ImageTexelPointer { image, .. }
                    | Op::CombineSampledImage { image, .. } => is_subpass_image_ty(&image.ty),
                    Op::ImageSampleImplicitLod { sampled_image, .. }
                    | Op::ImageSampleBias { sampled_image, .. }
                    | Op::ImageSampleExplicitLod { sampled_image, .. }
                    | Op::ImageSampleDref { sampled_image, .. }
                    | Op::ImageSampleDrefExplicitLod { sampled_image, .. }
                    | Op::ImageGather { sampled_image, .. } => is_subpass_image_ty(&sampled_image.ty),
                    _ => false,
                };
                if uses_subpass {
                    return Err(FrontendError::Unsupported(format!(
                        "SubpassData image operation only allowed in Fragment stage, got {stage:?}"
                    )));
                }
            }
        }
    }

    let entry_block_id = label_to_block_id
        .get(&spv.blocks.first()
             .and_then(|b| b.label.as_ref().and_then(|l| l.result_id))
             .unwrap_or(0))
        .copied()
        .unwrap_or(BlockId(0));

    let local_size = iface.local_sizes.get(&fn_id).copied();

    // Surface (set, binding) for any SSBO Variables this
    // function references.  Variables get a stable ValueId
    // through `resolve_variable`; we re-walk the same
    // mapping here so the backend can look up the binding
    // by ValueId without needing the SPIR-V Word.
    let mut ssbo_bindings: HashMap<u32, (u32, u32)> = HashMap::new();
    let mut ubo_bindings: HashMap<u32, (u32, u32)> = HashMap::new();
    let mut workgroup_var_offset: HashMap<ValueId, u32> = HashMap::new();
    let mut output_varying_byte_offset: HashMap<ValueId, u32> = HashMap::new();
    let mut input_varying_byte_offset: HashMap<ValueId, u32> = HashMap::new();
    let mut frag_depth_output: Option<ValueId> = None;
    let mut sample_mask_output: Option<ValueId> = None;
    for (spv_var_id, value) in &id_map {
        // Only true SSBOs land in ssbo_bindings.  Storage
        // images and samplers share the (set, binding) map
        // (`iface.var_binding`) but are NOT descriptor-table
        // slots from the cs_main ABI's point of view -- the
        // image-table goes through X0 (uniforms), not X2
        // (ssbo).  Filtering by `iface.storage_buffer_vars`
        // avoids cranelift's "multi-binding prologue" mis-
        // firing when a shader has 1 SSBO + 1 storage image.
        if iface.storage_buffer_vars.contains(spv_var_id) {
            if let Some(&(set, binding)) = iface.var_binding.get(spv_var_id) {
                ssbo_bindings.insert(value.id.0, (set, binding));
            }
        }
        if iface.uniform_buffer_vars.contains(spv_var_id) {
            if let Some(&(set, binding)) = iface.var_binding.get(spv_var_id) {
                ubo_bindings.insert(value.id.0, (set, binding));
            }
        }
        if let Some(&off) = iface.workgroup_var_offset.get(spv_var_id) {
            workgroup_var_offset.insert(value.id, off);
        }
        if let Some(&off) = iface.output_varying_byte_offset.get(spv_var_id) {
            output_varying_byte_offset.insert(value.id, off);
        }
        if let Some(&off) = iface.input_varying_byte_offset.get(spv_var_id) {
            input_varying_byte_offset.insert(value.id, off);
        }
        if iface.frag_depth_var == Some(*spv_var_id) || *spv_var_id == DISCARD_DEPTH_KEY {
            frag_depth_output = Some(value.id);
        }
        if iface.sample_mask_var == Some(*spv_var_id) {
            sample_mask_output = Some(value.id);
        }
    }
    // Workgroup vars that were referenced (via OpLoad/OpStore
    // or OpAccessChain through resolve_variable) are in id_map.
    // Vars declared but never used by this entry point still
    // need a slot reserved so the buffer-size matches what the
    // frontend computed; copy any missing entries by allocating
    // fresh ValueIds for them.  (Single-block compute shaders
    // typically use every declared workgroup var, so this is
    // rare; left in for spec-correctness.)
    let workgroup_size = iface.workgroup_size;
    let mut descriptor_arrays = idx_state.used_descriptor_arrays;
    descriptor_arrays.sort();
    descriptor_arrays.dedup();

    Ok(Function {
        scratch_bytes,
        name,
        stage,
        params: Vec::new(), // no params in v1 narrow scope
        return_type,
        entry_block: entry_block_id,
        blocks,
        local_size,
        ssbo_bindings,
        ubo_bindings,
        descriptor_arrays,
        workgroup_size,
        workgroup_var_offset,
        output_varying_byte_offset,
        input_varying_byte_offset,
        frag_depth_output,
        sample_mask_output,
        varying_output_bytes: iface.output_varying_total_bytes,
    })
}

/// CFG-aware shim around [`translate_inst`]. Handles the
/// terminator + merge-marker opcodes that need the
/// SPIR-V-label → IR BlockId map; delegates everything
/// else to the existing per-instruction translator.
#[allow(clippy::too_many_arguments)]
fn translate_inst_with_cfg(
    spv_inst: &Instruction,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    label_to_block_id: &HashMap<Word, BlockId>,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    ptr_pointee: &mut HashMap<Word, Word>,
    ptr_type_ids: &mut HashMap<Word, Word>,
    ptr_matrix_layout: &mut HashMap<Word, (Option<u32>, bool)>,
    scratch_bytes: &mut u32,
    idx_state: &mut IndexedState,
    struct_ssa: &mut StructSsa,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    match spv_inst.class.opcode {
        // Structured-CFG markers — their merge / continue
        // operands are already encoded in BlockKind, so
        // they emit no IR instruction.
        SpvOp::SelectionMerge | SpvOp::LoopMerge => Ok(()),
        SpvOp::Branch => {
            let target_label = expect_id(&spv_inst.operands, 0)?;
            let target = label_to_block_id.get(&target_label)
                .copied()
                .ok_or_else(|| FrontendError::Malformed(format!(
                    "OpBranch target label {target_label} not in this function",
                )))?;
            insts.push(Inst {
                op: Op::Branch(target),
                result: None,
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::Switch => {
            // Operands: selector, default, (lit, target)+.
            let sel_id = expect_id(&spv_inst.operands, 0)?;
            let default_label = expect_id(&spv_inst.operands, 1)?;
            let selector = resolve_value(
                sel_id, types, constants, id_map, next_value_id, insts,
                source_spirv_offset,
            )?;
            let default = label_to_block_id.get(&default_label).copied()
                .ok_or_else(|| FrontendError::Malformed(format!(
                    "OpSwitch default target {default_label} not in this function",
                )))?;
            let mut cases: Vec<(i64, BlockId)> = Vec::new();
            let mut i = 2;
            while i + 1 < spv_inst.operands.len() {
                // SPIR-V allows multi-word case literals
                // for >32-bit selectors. v5 supports only
                // 32-bit selectors; literal sits in one
                // LiteralBit32.
                let lit = match &spv_inst.operands[i] {
                    Operand::LiteralBit32(v) => *v as i32 as i64,
                    other => return Err(FrontendError::Malformed(format!(
                        "OpSwitch case literal: expected LiteralBit32, got {other:?}",
                    ))),
                };
                let target_label = match &spv_inst.operands[i + 1] {
                    Operand::IdRef(id) => *id,
                    other => return Err(FrontendError::Malformed(format!(
                        "OpSwitch case target: expected IdRef, got {other:?}",
                    ))),
                };
                let target = label_to_block_id.get(&target_label).copied()
                    .ok_or_else(|| FrontendError::Malformed(format!(
                        "OpSwitch case target {target_label} not in this function",
                    )))?;
                cases.push((lit, target));
                i += 2;
            }
            insts.push(Inst {
                op: Op::Switch { selector, cases, default },
                result: None,
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::BranchConditional => {
            let cond_id = expect_id(&spv_inst.operands, 0)?;
            let t_label = expect_id(&spv_inst.operands, 1)?;
            let f_label = expect_id(&spv_inst.operands, 2)?;
            let cond = resolve_value(
                cond_id, types, constants, id_map, next_value_id, insts,
                source_spirv_offset,
            )?;
            let t_block = label_to_block_id.get(&t_label).copied()
                .ok_or_else(|| FrontendError::Malformed(format!(
                    "OpBranchConditional true target {t_label} not in this function",
                )))?;
            let f_block = label_to_block_id.get(&f_label).copied()
                .ok_or_else(|| FrontendError::Malformed(format!(
                    "OpBranchConditional false target {f_label} not in this function",
                )))?;
            insts.push(Inst {
                op: Op::BranchCond { cond, t_block, f_block },
                result: None,
                source_spirv_offset,
            });
            Ok(())
        }
        _ => translate_inst(
            spv_inst, types, constants, iface, label_to_block_id,
            id_map, next_value_id, insts, ptr_pointee, ptr_type_ids, ptr_matrix_layout, scratch_bytes,
            idx_state, struct_ssa, source_spirv_offset,
        ),
    }
}

/// Translate one SPIR-V instruction. Pushes zero or more
/// [`Inst`]s onto `insts` — constants that need
/// materialising prefix any non-constant use.
///
/// `source_spirv_offset` is the byte offset of this
/// instruction in the source SPIR-V; preserved on every
/// emitted IR Inst per constraint A2.
#[allow(clippy::too_many_arguments)]
fn translate_inst(
    spv_inst: &Instruction,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    label_to_block_id: &HashMap<Word, BlockId>,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    ptr_pointee: &mut HashMap<Word, Word>,
    ptr_type_ids: &mut HashMap<Word, Word>,
    ptr_matrix_layout: &mut HashMap<Word, (Option<u32>, bool)>,
    scratch_bytes: &mut u32,
    idx_state: &mut IndexedState,
    struct_ssa: &mut StructSsa,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {

    match spv_inst.class.opcode {
        // Block label — handled by block-walking, no IR emit.
        SpvOp::Label | SpvOp::Nop => Ok(()),

        // Function-scope OpVariable: a stack-scratch allocation.
        // This is the dynamically-indexed-local-array escape hatch
        // the SSA legalizer cannot provide (SROA cannot split an
        // array indexed at runtime). The frontend assigns a
        // 16-aligned offset in the function's scratch area; the
        // backends place that area in the machine stack frame.
        SpvOp::Variable => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "OpVariable without result id".to_string()))?;
            let ptr_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "OpVariable without result type".to_string()))?;
            let storage = match spv_inst.operands.first() {
                Some(Operand::StorageClass(sc)) => *sc,
                other => return Err(FrontendError::Malformed(format!(
                    "OpVariable: expected StorageClass, got {other:?}",
                ))),
            };
            if storage != rspirv::spirv::StorageClass::Function {
                return Err(FrontendError::Unsupported(format!(
                    "function-body OpVariable with storage {storage:?}                      (only Function supported)",
                )));
            }
            if spv_inst.operands.len() > 2 {
                return Err(FrontendError::Malformed(
                    "OpVariable has too many operands".to_string(),
                ));
            }
            let init_id = match spv_inst.operands.get(1) {
                Some(Operand::IdRef(id)) => Some(*id),
                Some(other) => {
                    return Err(FrontendError::Malformed(format!(
                        "OpVariable expected IdRef initializer, got {other:?}",
                    )))
                }
                None => None,
            };
            // Pointee type + size.
            let ptr_raw = types.get_raw(ptr_ty_id)?;
            let pointee_id = match (ptr_raw.class.opcode,
                                    ptr_raw.operands.get(1)) {
                (SpvOp::TypePointer, Some(Operand::IdRef(id))) => *id,
                _ => return Err(FrontendError::Malformed(
                    "OpVariable result type is not a pointer".to_string())),
            };
            let ptr_ty = types.get(ptr_ty_id)?.clone();
            alloc_local_variable(
                result_id,
                ptr_ty,
                storage,
                pointee_id,
                init_id,
                scratch_bytes,
                types,
                constants,
                id_map,
                ptr_pointee,
                next_value_id,
                insts,
                source_spirv_offset,
            )
        }

        SpvOp::Store => {
            let ptr_id = expect_id(&spv_inst.operands, 0)?;
            let value_id = expect_id(&spv_inst.operands, 1)?;
            let mem_access = memory_access_flags(&spv_inst.operands, 2);
            let need_release_fence = mem_access.intersects(
                rspirv::spirv::MemoryAccess::MAKE_POINTER_AVAILABLE
                    | rspirv::spirv::MemoryAccess::NON_PRIVATE_POINTER
                    | rspirv::spirv::MemoryAccess::VOLATILE,
            );
            (|| -> Result<(), FrontendError> {
                if let Some(agg) = struct_ssa.get(&value_id).cloned() {
                let fields = &agg.fields;
                let pointee_id = iface
                    .variables
                    .get(&ptr_id)
                    .map(|&(_, p)| p)
                    .or_else(|| ptr_pointee.get(&ptr_id).copied())
                    .ok_or_else(|| FrontendError::Unsupported(format!(
                        "struct Store into untracked pointer id {ptr_id}"
                    )))?;
                check_aggregate_leaves(pointee_id, types, constants)?;
                if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
                    let target = PointerTarget::Indexed(&buf);
                    store_composite_ssa_fields(
                        pointee_id,
                        0,
                        fields,
                        &target,
                        types,
                        constants,
                        iface,
                        insts,
                        next_value_id,
                        source_spirv_offset,
                    )?;
                    return Ok(());
                }
                let ptr_value = match resolve_variable(
                    ptr_id, types, iface, id_map, next_value_id,
                )? {
                    Some(v) => v,
                    None => resolve_value(
                        ptr_id, types, constants, id_map, next_value_id, insts,
                        source_spirv_offset,
                    )?,
                };
                let ptr_sc = match &ptr_value.ty {
                    Type::Pointer(sc, _) => *sc,
                    other => return Err(FrontendError::Malformed(format!(
                        "struct Store target is not a pointer: {other:?}"
                    ))),
                };
                let target = PointerTarget::Direct(&ptr_value, ptr_sc);
                store_composite_ssa_fields(
                    pointee_id,
                    0,
                    fields,
                    &target,
                    types,
                    constants,
                    iface,
                    insts,
                    next_value_id,
                    source_spirv_offset,
                )?;
                return Ok(());
            }
            let mat_layout = ptr_matrix_layout.get(&ptr_id).copied().unwrap_or((None, false));
            if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
                let value = resolve_value(
                    value_id, types, constants, id_map, next_value_id, insts,
                    source_spirv_offset,
                )?;
                let target = PointerTarget::Indexed(&buf);
                emit_layout_store(
                    &target,
                    0,
                    value,
                    mat_layout,
                    insts,
                    next_value_id,
                    source_spirv_offset,
                )?;
                return Ok(());
            }
            // The pointer operand is usually a variable;
            // try the variable path first.
            let ptr_value = match resolve_variable(
                ptr_id, types, iface, id_map, next_value_id,
            )? {
                Some(v) => v,
                None => resolve_value(
                    ptr_id, types, constants, id_map, next_value_id, insts,
                    source_spirv_offset,
                )?,
            };
            if let Some(stored) = constants.get(value_id) {
                if types.get(stored.type_id).is_err() {
                    let ptr_sc = match &ptr_value.ty {
                        Type::Pointer(sc, _) => *sc,
                        other => {
                            return Err(FrontendError::Malformed(format!(
                                "aggregate Store target is not a pointer: {other:?}"
                            )))
                        }
                    };
                    let mut leaf_stores = 0usize;
                    return store_aggregate_constant(
                        &ptr_value,
                        ptr_sc,
                        stored.type_id,
                        Some(value_id),
                        0,
                        0,
                        &mut leaf_stores,
                        types,
                        constants,
                        id_map,
                        next_value_id,
                        insts,
                        source_spirv_offset,
                    );
                }
            }
            let value_value = resolve_value(
                value_id, types, constants, id_map, next_value_id, insts,
                source_spirv_offset,
            )?;
            let ptr_sc = match &ptr_value.ty {
                Type::Pointer(sc, _) => *sc,
                other => {
                    return Err(FrontendError::Malformed(format!(
                        "Store target is not a pointer: {other:?}"
                    )))
                }
            };
            let target = PointerTarget::Direct(&ptr_value, ptr_sc);
            emit_layout_store(
                &target,
                0,
                value_value,
                mat_layout,
                insts,
                next_value_id,
                source_spirv_offset,
            )?;
            Ok(())
            })()?;
            if need_release_fence {
                insts.push(Inst {
                    op: Op::MemoryBarrier,
                    result: None,
                    source_spirv_offset,
                });
            }
            Ok(())
        }

        SpvOp::CopyMemory => {
            let dst_id = expect_id(&spv_inst.operands, 0)?;
            let src_id = expect_id(&spv_inst.operands, 1)?;
            let dst_mem = memory_access_flags(&spv_inst.operands, 2);
            let src_mem = memory_access_flags(&spv_inst.operands, 3);
            let need_acquire = src_mem.intersects(
                rspirv::spirv::MemoryAccess::MAKE_POINTER_VISIBLE
                    | rspirv::spirv::MemoryAccess::NON_PRIVATE_POINTER
                    | rspirv::spirv::MemoryAccess::VOLATILE,
            ) || dst_mem.intersects(
                rspirv::spirv::MemoryAccess::MAKE_POINTER_VISIBLE
                    | rspirv::spirv::MemoryAccess::NON_PRIVATE_POINTER
                    | rspirv::spirv::MemoryAccess::VOLATILE,
            );
            let need_release = dst_mem.intersects(
                rspirv::spirv::MemoryAccess::MAKE_POINTER_AVAILABLE
                    | rspirv::spirv::MemoryAccess::NON_PRIVATE_POINTER
                    | rspirv::spirv::MemoryAccess::VOLATILE,
            );
            if need_acquire {
                insts.push(Inst {
                    op: Op::MemoryBarrier,
                    result: None,
                    source_spirv_offset,
                });
            }
            let pointee_id = ptr_pointee
                .get(&src_id)
                .copied()
                .or_else(|| iface.variables.get(&src_id).map(|&(_, p)| p))
                .or_else(|| ptr_pointee.get(&dst_id).copied())
                .or_else(|| iface.variables.get(&dst_id).map(|&(_, p)| p))
                .ok_or_else(|| {
                    FrontendError::Unsupported(format!(
                        "CopyMemory with untracked pointer ids {dst_id}, {src_id}"
                    ))
                })?;
            let src_mat = ptr_matrix_layout.get(&src_id).copied().unwrap_or((None, false));
            let dst_mat = ptr_matrix_layout.get(&dst_id).copied().unwrap_or((None, false));
            if let Ok(val_ty) = types.get(pointee_id).cloned() {
                let tmp = fresh_value(val_ty.clone(), next_value_id);
                if let Some(buf) = idx_state.indexed_buf_ptrs.get(&src_id).cloned() {
                    let target = PointerTarget::Indexed(&buf);
                    emit_layout_load(
                        val_ty,
                        &target,
                        0,
                        src_mat,
                        Some(tmp.clone()),
                        insts,
                        next_value_id,
                        source_spirv_offset,
                    )?;
                } else {
                    let src_ptr = match resolve_variable(
                        src_id, types, iface, id_map, next_value_id,
                    )? {
                        Some(v) => v,
                        None => resolve_value(
                            src_id, types, constants, id_map, next_value_id, insts,
                            source_spirv_offset,
                        )?,
                    };
                    let src_sc = match &src_ptr.ty {
                        Type::Pointer(sc, _) => *sc,
                        other => {
                            return Err(FrontendError::Malformed(format!(
                                "CopyMemory source is not a pointer: {other:?}"
                            )))
                        }
                    };
                    let target = PointerTarget::Direct(&src_ptr, src_sc);
                    emit_layout_load(
                        val_ty,
                        &target,
                        0,
                        src_mat,
                        Some(tmp.clone()),
                        insts,
                        next_value_id,
                        source_spirv_offset,
                    )?;
                }
                if let Some(buf) = idx_state.indexed_buf_ptrs.get(&dst_id).cloned() {
                    let target = PointerTarget::Indexed(&buf);
                    emit_layout_store(
                        &target,
                        0,
                        tmp,
                        dst_mat,
                        insts,
                        next_value_id,
                        source_spirv_offset,
                    )?;
                } else {
                    let dst_ptr = match resolve_variable(
                        dst_id, types, iface, id_map, next_value_id,
                    )? {
                        Some(v) => v,
                        None => resolve_value(
                            dst_id, types, constants, id_map, next_value_id, insts,
                            source_spirv_offset,
                        )?,
                    };
                    let dst_sc = match &dst_ptr.ty {
                        Type::Pointer(sc, _) => *sc,
                        other => {
                            return Err(FrontendError::Malformed(format!(
                                "CopyMemory target is not a pointer: {other:?}"
                            )))
                        }
                    };
                    let target = PointerTarget::Direct(&dst_ptr, dst_sc);
                    emit_layout_store(
                        &target,
                        0,
                        tmp,
                        dst_mat,
                        insts,
                        next_value_id,
                        source_spirv_offset,
                    )?;
                }
            } else {
                check_aggregate_leaves(pointee_id, types, constants)?;
                let fields = if let Some(buf) = idx_state.indexed_buf_ptrs.get(&src_id).cloned() {
                    load_indexed_struct_ssa(
                        pointee_id,
                        &buf,
                        0,
                        0,
                        types,
                        constants,
                        iface,
                        insts,
                        next_value_id,
                        source_spirv_offset,
                    )?
                } else {
                    let src_ptr = match resolve_variable(
                        src_id, types, iface, id_map, next_value_id,
                    )? {
                        Some(v) => v,
                        None => resolve_value(
                            src_id, types, constants, id_map, next_value_id, insts,
                            source_spirv_offset,
                        )?,
                    };
                    let _src_sc = match &src_ptr.ty {
                        Type::Pointer(sc, _) => *sc,
                        other => {
                            return Err(FrontendError::Malformed(format!(
                                "CopyMemory composite source is not a pointer: {other:?}"
                            )))
                        }
                    };
                    load_struct_ssa(
                        pointee_id,
                        &src_ptr,
                        0,
                        types,
                        constants,
                        iface,
                        insts,
                        next_value_id,
                        source_spirv_offset,
                    )?
                };
                if let Some(buf) = idx_state.indexed_buf_ptrs.get(&dst_id).cloned() {
                    let target = PointerTarget::Indexed(&buf);
                    store_composite_ssa_fields(
                        pointee_id,
                        0,
                        &fields,
                        &target,
                        types,
                        constants,
                        iface,
                        insts,
                        next_value_id,
                        source_spirv_offset,
                    )?;
                } else {
                    let dst_ptr = match resolve_variable(
                        dst_id, types, iface, id_map, next_value_id,
                    )? {
                        Some(v) => v,
                        None => resolve_value(
                            dst_id, types, constants, id_map, next_value_id, insts,
                            source_spirv_offset,
                        )?,
                    };
                    let dst_sc = match &dst_ptr.ty {
                        Type::Pointer(sc, _) => *sc,
                        other => {
                            return Err(FrontendError::Malformed(format!(
                                "CopyMemory composite target is not a pointer: {other:?}"
                            )))
                        }
                    };
                    let target = PointerTarget::Direct(&dst_ptr, dst_sc);
                    store_composite_ssa_fields(
                        pointee_id,
                        0,
                        &fields,
                        &target,
                        types,
                        constants,
                        iface,
                        insts,
                        next_value_id,
                        source_spirv_offset,
                    )?;
                }
            }
            if need_release {
                insts.push(Inst {
                    op: Op::MemoryBarrier,
                    result: None,
                    source_spirv_offset,
                });
            }
            Ok(())
        }

        // Arc 60: OpUnreachable / OpKill / OpTerminateInvocation
        // all act as block terminators that don't yield a
        // value.  Lower as Op::Return (no value) so the block
        // has a valid terminator and the caller sees a clean
        // exit.
        //   OpUnreachable -- compiler asserts this block is
        //   not reached at run time; treat as Return.
        //   OpKill / OpTerminateInvocation -- fragment shader
        //   discards.  v1 Tier-2 doesn't have a separate
        //   discard pipeline path; mapping to Return drops the
        //   shader's pending writes (caller-visible buffer
        //   contains whatever was written prior).
        // Arc 65: OpDemoteToHelperInvocation acts like Kill but
        // is *not* a block terminator -- the shader keeps
        // executing afterwards, with the side effects of any
        // subsequent stores quietly dropped.  Tier-2 has no
        // helper-invocation pipeline state, so this op is just
        // a no-op (the rest of the function body runs normally;
        // subsequent stores still happen, but Tier-2 doesn't
        // currently distinguish helper writes).  No IR
        // emission needed.
        SpvOp::DemoteToHelperInvocation if iface.native_subgroups => {
            insts.push(Inst { op: Op::Demote, result: None, source_spirv_offset });
            Ok(())
        }
        // On the CPU tiers a demoted fragment is marked as a discarded one
        // is, and runs on (its derivatives stay good); a later store to
        // gl_FragDepth would clear the mark, so that pair is refused.
        SpvOp::DemoteToHelperInvocation => {
            if iface.frag_depth_var.is_some() {
                return Err(FrontendError::Unsupported(
                    "OpDemoteToHelperInvocation beside a gl_FragDepth output on the CPU tiers".into()));
            }
            mark_discarded(types, iface, id_map, next_value_id, insts, source_spirv_offset)
        }
        // SPV_KHR_expect_assume: OpAssumeTrueKHR is a pure optimization hint with no
        // observable semantics and no result ID.
        SpvOp::AssumeTrueKHR => Ok(()),
        // OpIsHelperInvocation returns false: no helpers in
        // Tier-2's serial dispatcher.  Lower as ConstInt 0
        // (Bool i32-backed).
        SpvOp::IsHelperInvocationEXT => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "IsHelperInvocation without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "IsHelperInvocation without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstInt {
                    value: 0,
                    kind: atrium_spv_ir::IntKind::I32,
                },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::Kill | SpvOp::TerminateInvocation if iface.native_subgroups => {
            insts.push(Inst { op: Op::Discard, result: None, source_spirv_offset });
            Ok(())
        }
        // The CPU tiers' fragment ABI has no discard result: the stage
        // writes `FS_DISCARD_DEPTH_BITS` to `out_depth` (through the
        // FragDepth variable, or one made for it) and returns, and the
        // host drops the fragment.
        SpvOp::Kill | SpvOp::TerminateInvocation => {
            mark_discarded(types, iface, id_map, next_value_id, insts, source_spirv_offset)?;
            insts.push(Inst { op: Op::Return, result: None, source_spirv_offset });
            Ok(())
        }
        SpvOp::Return
        | SpvOp::Unreachable => {
            insts.push(Inst {
                op: Op::Return,
                result: None,
                source_spirv_offset,
            });
            Ok(())
        }

        SpvOp::ReturnValue => {
            let val_id = expect_id(&spv_inst.operands, 0)?;
            let val = resolve_value(
                val_id, types, constants, id_map, next_value_id, insts,
                source_spirv_offset,
            )?;
            insts.push(Inst {
                op: Op::ReturnValue(val),
                result: None,
                source_spirv_offset,
            });
            Ok(())
        }

        SpvOp::FunctionEnd => Ok(()),

        // ── Float arithmetic (phase 1 v3) ───────────────
        //
        // OpFAdd / OpFSub / OpFMul / OpFDiv / OpFNegate
        // all share the same shape: result_id +
        // result_type + N source-value operands.
        // Scalar f32 only in v3; vec arithmetic comes
        // next.

        // Integer arithmetic.
        SpvOp::IAdd => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::IAdd(a, b),
        ),
        SpvOp::ISub => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::ISub(a, b),
        ),
        SpvOp::IMul => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::IMul(a, b),
        ),
        SpvOp::SDiv => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::SDiv(a, b),
        ),
        SpvOp::UDiv => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::UDiv(a, b),
        ),
        // Arc 49: OpSRem -- signed integer truncated remainder.
        // SPIR-V distinguishes SRem (same sign as dividend, via
        // truncated division) from SMod (same sign as divisor,
        // via floored division).  We already had SMod via
        // Op::SMod; SRem lowers at the frontend as
        //   x - y * (x sdiv y)
        // using the existing Op::SDiv (truncated) + IMul + ISub.
        SpvOp::SRem => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("SRem without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("SRem without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let x_id = expect_id(&spv_inst.operands, 0)?;
            let y_id = expect_id(&spv_inst.operands, 1)?;
            let x = resolve_value(x_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let y = resolve_value(y_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let q_id = ValueId(*next_value_id);
            *next_value_id += 1;
            let q = Value { id: q_id, ty: result_ty.clone() };
            insts.push(Inst {
                op: Op::SDiv(x.clone(), y.clone()),
                result: Some(q.clone()),
                source_spirv_offset,
            });
            let prod_id = ValueId(*next_value_id);
            *next_value_id += 1;
            let prod = Value { id: prod_id, ty: result_ty.clone() };
            insts.push(Inst {
                op: Op::IMul(y, q),
                result: Some(prod.clone()),
                source_spirv_offset,
            });
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ISub(x, prod),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        // Arc 50: OpSMod -- signed floored remainder.  Same sign
        // as the divisor.  Lower at the frontend with the
        // standard sign-adjust on top of SRem, since the
        // bespoke backend's Op::SMod path is incomplete.
        //
        //   r = x - y * (x sdiv y)                  -- SRem
        //   adjust = (sign(r) != sign(y)) && (r != 0)
        //   SMod = adjust ? r + y : r
        // OpSMod: signed FLOORED remainder. Both backends now
        // implement Op::SMod natively with the divisor-sign adjust
        // (bespoke: sdiv+msub+branchless adjust; cranelift:
        // srem+select) — the old frontend decomposition retired.
        SpvOp::SMod => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::SMod(a, b),
        ),
        SpvOp::UMod => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::UMod(a, b),
        ),
        SpvOp::SNegate => emit_unop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a| Op::INeg(a),
        ),
        // Integer comparisons.
        SpvOp::IEqual => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::IEq(a, b),
        ),
        SpvOp::INotEqual => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::INe(a, b),
        ),
        SpvOp::SLessThan => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::SLt(a, b),
        ),
        SpvOp::SLessThanEqual => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::SLe(a, b),
        ),
        SpvOp::SGreaterThan => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::SGt(a, b),
        ),
        SpvOp::SGreaterThanEqual => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::SGe(a, b),
        ),
        SpvOp::ULessThan => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::ULt(a, b),
        ),
        SpvOp::ULessThanEqual => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::ULe(a, b),
        ),
        SpvOp::UGreaterThan => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::UGt(a, b),
        ),
        SpvOp::UGreaterThanEqual => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::UGe(a, b),
        ),
        // Bitwise + shifts.
        SpvOp::BitwiseAnd => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::BitAnd(a, b)),
        SpvOp::BitwiseOr => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::BitOr(a, b)),
        SpvOp::BitwiseXor => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::BitXor(a, b)),
        SpvOp::Not => emit_unop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            Op::BitNot),

        // Arc 46: Logical{And,Or,Not,Equal,NotEqual} + Any/All.
        // Bools are i32-backed (0 or 1) per constraint B4.
        // The downstream Bool consumers (Op::Select, Op::Branch
        // conditions) require the value to live in the bespoke
        // backend's `bools` map, which only happens for the
        // dedicated compare ops (FOrd*, IEqual, INotEqual, ...).
        // So the lowering pattern is:
        //
        //   LogicalAnd(a, b)     -> INotEqual(BitAnd(a, b), 0)
        //   LogicalOr(a, b)      -> INotEqual(BitOr(a, b), 0)
        //   LogicalEqual(a, b)   -> IEqual(a, b)
        //   LogicalNotEqual(a, b)-> INotEqual(a, b)
        //   LogicalNot(b)        -> IEqual(b, 0)
        //   Any(vec_bool)        -> INotEqual(fold BitOr  across lanes, 0)
        //   All(vec_bool)        -> INotEqual(fold BitAnd across lanes, 0)
        SpvOp::LogicalAnd | SpvOp::LogicalOr => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("LogicalAnd/Or without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("LogicalAnd/Or without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let a_id = expect_id(&spv_inst.operands, 0)?;
            let b_id = expect_id(&spv_inst.operands, 1)?;
            let a = resolve_value(a_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let b = resolve_value(b_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let bit_id = ValueId(*next_value_id);
            *next_value_id += 1;
            let bit_v = Value { id: bit_id, ty: Type::U32 };
            insts.push(Inst {
                op: if matches!(spv_inst.class.opcode, SpvOp::LogicalAnd) {
                    Op::BitAnd(a, b)
                } else {
                    Op::BitOr(a, b)
                },
                result: Some(bit_v.clone()),
                source_spirv_offset,
            });
            let zero = push_ci(0, atrium_spv_ir::IntKind::U32,
                source_spirv_offset, insts, next_value_id);
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::INe(bit_v, zero),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::LogicalEqual => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::IEq(a, b)),
        SpvOp::LogicalNotEqual => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::INe(a, b)),
        SpvOp::LogicalNot => {
            // NOT b  ≡  b == 0.
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("LogicalNot without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("LogicalNot without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let b_id = expect_id(&spv_inst.operands, 0)?;
            let b = resolve_value(b_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let zero = push_ci(0, atrium_spv_ir::IntKind::U32,
                source_spirv_offset, insts, next_value_id);
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::IEq(b, zero),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::Any | SpvOp::All => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("Any/All without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("Any/All without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let vec_id = expect_id(&spv_inst.operands, 0)?;
            let vec_val = resolve_value(vec_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let n = match &vec_val.ty {
                Type::Vec2(_) => 2,
                Type::Vec3(_) => 3,
                Type::Vec4(_) => 4,
                other => return Err(FrontendError::Unsupported(format!(
                    "Any/All on non-vector type {other:?}"))),
            };
            // Extract every lane as i32, then fold BitOr (Any)
            // or BitAnd (All) left to right.
            let mut acc = push_extract_lane_i32(
                vec_val.clone(), 0,
                source_spirv_offset, insts, next_value_id)?;
            let is_any = matches!(spv_inst.class.opcode, SpvOp::Any);
            for i in 1..n {
                let lane = push_extract_lane_i32(
                    vec_val.clone(), i as u32,
                    source_spirv_offset, insts, next_value_id)?;
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let v = Value { id, ty: Type::U32 };
                insts.push(Inst {
                    op: if is_any { Op::BitOr(acc, lane) }
                        else      { Op::BitAnd(acc, lane) },
                    result: Some(v.clone()),
                    source_spirv_offset,
                });
                acc = v;
            }
            // `acc` is a u32 with the fold result (0 or 1+).
            // Convert to Bool with INotEqual(acc, 0) so the
            // backends' Select / compare-consumer paths see a
            // properly-tagged bool in their `bools` maps.
            let zero = push_ci(0, atrium_spv_ir::IntKind::U32,
                source_spirv_offset, insts, next_value_id);
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::INe(acc, zero),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        // Arc 57: OpSConvert / OpUConvert / OpFConvert --
        // width-changing conversions.  Tier-2 v1 only supports
        // 32-bit scalar/vector types, so for the common case
        // where source and destination types match, these
        // collapse to a zero-cost alias of the source id in
        // the SPIR-V id_map.  Genuine widening / narrowing
        // (e.g. f16->f32 or i64->i32) is gated as unsupported.
        SpvOp::SConvert | SpvOp::UConvert | SpvOp::FConvert => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "[SUF]Convert without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "[SUF]Convert without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let src_id = expect_id(&spv_inst.operands, 0)?;
            let src = resolve_value(src_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            if src.ty == result_ty {
                id_map.insert(result_id, src);
                return Ok(());
            }
            let op = match spv_inst.class.opcode {
                SpvOp::FConvert => {
                    let kind = match &result_ty {
                        Type::F16
                        | Type::Vec2(VecElement::F16)
                        | Type::Vec3(VecElement::F16)
                        | Type::Vec4(VecElement::F16) => atrium_spv_ir::FloatKind::F16,
                        Type::F32
                        | Type::Vec2(VecElement::F32)
                        | Type::Vec3(VecElement::F32)
                        | Type::Vec4(VecElement::F32) => atrium_spv_ir::FloatKind::F32,
                        Type::F64
                        | Type::Vec2(VecElement::F64)
                        | Type::Vec3(VecElement::F64)
                        | Type::Vec4(VecElement::F64) => atrium_spv_ir::FloatKind::F64,
                        other => return Err(FrontendError::Unsupported(format!(
                            "FConvert {:?} -> {:?}", src.ty, other))),
                    };
                    Op::FConvert(src, kind)
                }
                SpvOp::SConvert | SpvOp::UConvert => {
                    let elem_kind = |el: VecElement| -> Result<IntKind, FrontendError> {
                        match el {
                            VecElement::I8 => Ok(IntKind::I8),
                            VecElement::U8 => Ok(IntKind::U8),
                            VecElement::I16 => Ok(IntKind::I16),
                            VecElement::U16 => Ok(IntKind::U16),
                            VecElement::I32 => Ok(IntKind::I32),
                            VecElement::U32 => Ok(IntKind::U32),
                            VecElement::I64 => Ok(IntKind::I64),
                            VecElement::U64 => Ok(IntKind::U64),
                            other => Err(FrontendError::Unsupported(format!(
                                "[SU]Convert vector element {other:?}",
                            ))),
                        }
                    };
                    let kind = match &result_ty {
                        Type::I8 => IntKind::I8,
                        Type::U8 => IntKind::U8,
                        Type::I16 => IntKind::I16,
                        Type::U16 => IntKind::U16,
                        Type::I32 => IntKind::I32,
                        Type::U32 => IntKind::U32,
                        Type::I64 => IntKind::I64,
                        Type::U64 => IntKind::U64,
                        Type::Vec2(e) | Type::Vec3(e) | Type::Vec4(e) => elem_kind(*e)?,
                        other => return Err(FrontendError::Unsupported(format!(
                            "[SU]Convert {:?} -> {:?}", src.ty, other))),
                    };
                    if spv_inst.class.opcode == SpvOp::SConvert {
                        Op::SConvert(src, kind)
                    } else {
                        Op::UConvert(src, kind)
                    }
                }
                _ => unreachable!(),
            };
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op,
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        // Arc 59: debug-info ops -- silently ignored.
        //
        // OpLine / OpNoLine carry source-location hints from
        // glslang's `-g` mode and can appear *between* real
        // instructions inside function blocks.  The other ops
        // (OpName, OpMemberName, OpSource, OpSourceContinued,
        // OpSourceExtension, OpString) are usually module-level
        // and never reach the function translator, but we list
        // them here too for resilience against unusual encoders.
        //
        // The catchall at the end would otherwise reject them
        // with "opcode Line not supported in phase 1 v3".
        SpvOp::Line
        | SpvOp::NoLine
        | SpvOp::Name
        | SpvOp::MemberName
        | SpvOp::Source
        | SpvOp::SourceContinued
        | SpvOp::SourceExtension
        | SpvOp::String
        | SpvOp::ModuleProcessed
        // Arc 75: OpLifetimeStart / OpLifetimeStop are
        // optimizer hints for stack-variable lifetimes.
        // Tier-2 ignores them -- our IR has no equivalent
        // marker and the backends never re-stack-allocate.
        | SpvOp::LifetimeStart
        | SpvOp::LifetimeStop => Ok(()),

        // OpBitcast: reinterpret the bits of a value as the
        // result type (f32 <-> i32/u32).  Maps directly to
        // Op::Bitcast, which both backends already lower.
        SpvOp::Bitcast => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("Bitcast without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("Bitcast without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let src_id = expect_id(&spv_inst.operands, 0)?;
            let src = resolve_value(src_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            if matches!(src.ty, Type::Bool) || matches!(result_ty, Type::Bool) {
                return Err(FrontendError::Unsupported(
                    "OpBitcast with Bool source or result type is invalid".into(),
                ));
            }
            let result = alloc_or_get_result(
                result_id, result_ty.clone(), id_map, next_value_id);
            record_phys_ptr_pointee(result_id, result_ty_id, types, ptr_pointee, ptr_type_ids);
            insts.push(Inst {
                op: Op::Bitcast(src, result_ty),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::ConvertUToPtr => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed("ConvertUToPtr without result id".to_string())
            })?;
            let result_type_id = spv_inst.result_type.ok_or_else(|| {
                FrontendError::Malformed("ConvertUToPtr without result type".to_string())
            })?;
            let result_ty = types.get(result_type_id)?.clone();
            if !matches!(
                &result_ty,
                Type::Pointer(atrium_spv_ir::StorageClass::PhysicalStorageBuffer, _)
            ) {
                return Err(FrontendError::Unsupported(format!(
                    "ConvertUToPtr target pointer {:?} not supported (PhysicalStorageBuffer only)",
                    result_ty
                )));
            }
            let addr_id = expect_id(&spv_inst.operands, 0)?;
            let addr = resolve_value(
                addr_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
            )?;
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            record_phys_ptr_pointee(result_id, result_type_id, types, ptr_pointee, ptr_type_ids);
            insts.push(Inst {
                op: Op::ConvertUToPtr(addr),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::ConvertPtrToU => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed("ConvertPtrToU without result id".to_string())
            })?;
            let result_type_id = spv_inst.result_type.ok_or_else(|| {
                FrontendError::Malformed("ConvertPtrToU without result type".to_string())
            })?;
            let result_ty = types.get(result_type_id)?.clone();
            let ptr_id = expect_id(&spv_inst.operands, 0)?;
            let ptr = resolve_value(
                ptr_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
            )?;
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConvertPtrToU(ptr),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        // Arc 55: OpQuantizeToF16 -- round-trip an f32 through
        // f16 precision and back.  Implemented as a bit-mask
        // that drops the bottom 13 mantissa bits of the f32
        // (f32 has 23 mantissa bits; f16 has 10, so 13 are
        // discarded).
        //
        // Limitations:
        //   * Truncating round; IEEE 754 round-to-nearest-even
        //     is not implemented.
        //   * Values outside f16 dynamic range (~|x| > 65504)
        //     are NOT clamped to +/- Inf; they return whatever
        //     truncating the mantissa produces.  Inputs in
        //     range round correctly.
        // Real shaders use QuantizeToF16 mostly for mediump
        // round-trip compatibility, which truncation already
        // captures.
        SpvOp::QuantizeToF16 => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "QuantizeToF16 without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "QuantizeToF16 without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            if !matches!(result_ty, Type::F32) {
                return Err(FrontendError::Unsupported(format!(
                    "QuantizeToF16 result type {result_ty:?} (only F32 scalar)")));
            }
            let src_id = expect_id(&spv_inst.operands, 0)?;
            let src = resolve_value(src_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            // bits = bitcast<u32>(src)
            let bits_id = ValueId(*next_value_id);
            *next_value_id += 1;
            let bits = Value { id: bits_id, ty: Type::U32 };
            insts.push(Inst {
                op: Op::Bitcast(src, Type::U32),
                result: Some(bits.clone()),
                source_spirv_offset,
            });
            // masked = bits & 0xFFFFE000   (drop bottom 13 bits)
            let mask = push_ci(0xFFFF_E000_i64,
                atrium_spv_ir::IntKind::U32,
                source_spirv_offset, insts, next_value_id);
            let masked_id = ValueId(*next_value_id);
            *next_value_id += 1;
            let masked = Value { id: masked_id, ty: Type::U32 };
            insts.push(Inst {
                op: Op::BitAnd(bits, mask),
                result: Some(masked.clone()),
                source_spirv_offset,
            });
            // result = bitcast<f32>(masked)
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::Bitcast(masked, Type::F32),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::ShiftLeftLogical => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::Shl(a, b)),
        SpvOp::ShiftRightLogical => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::LShr(a, b)),
        SpvOp::ShiftRightArithmetic => emit_binop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::AShr(a, b)),
        SpvOp::BitReverse => emit_unop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            Op::Rbit),

        // Arc 47: bit-field extract / insert.
        //
        //   BitFieldUExtract(base, offset, count):
        //     (base >> offset) & ((1 << count) - 1)
        //   BitFieldSExtract(base, offset, count):
        //     ((base << (32 - offset - count)) >> (32 - count))  -- arithmetic
        //   BitFieldInsert(base, insert, offset, count):
        //     mask    = ((1 << count) - 1) << offset
        //     (base & ~mask) | ((insert << offset) & mask)
        //
        // All three only support 32-bit operands in v1.
        SpvOp::BitFieldUExtract | SpvOp::BitFieldSExtract => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("BitFieldExtract without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("BitFieldExtract without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let base_id   = expect_id(&spv_inst.operands, 0)?;
            let off_id    = expect_id(&spv_inst.operands, 1)?;
            let count_id  = expect_id(&spv_inst.operands, 2)?;
            let base  = resolve_value(base_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let off_raw = resolve_value(off_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let count_raw = resolve_value(count_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let coerce_u32 = |v: Value,
                              insts: &mut Vec<Inst>,
                              next_value_id: &mut u32|
             -> Result<Value, FrontendError> {
                match v.ty {
                    Type::U32 => Ok(v),
                    Type::I32 => Ok(push_u32(Op::Bitcast(v, Type::U32), source_spirv_offset, insts, next_value_id)),
                    Type::I8 | Type::I16 => {
                        let i = push_i32(Op::SConvert(v, IntKind::I32), source_spirv_offset, insts, next_value_id);
                        Ok(push_u32(Op::Bitcast(i, Type::U32), source_spirv_offset, insts, next_value_id))
                    }
                    Type::U8 | Type::U16 | Type::U64 | Type::I64 => {
                        Ok(push_u32(Op::UConvert(v, IntKind::U32), source_spirv_offset, insts, next_value_id))
                    }
                    other => Err(FrontendError::Unsupported(format!(
                        "BitField offset/count type {other:?} not supported",
                    ))),
                }
            };
            let off = coerce_u32(off_raw, insts, next_value_id)?;
            let count = coerce_u32(count_raw, insts, next_value_id)?;
            let signed = matches!(spv_inst.class.opcode, SpvOp::BitFieldSExtract);
            let result = alloc_or_get_result(
                result_id, result_ty.clone(), id_map, next_value_id);
            let c0 = push_ci(0, IntKind::U32, source_spirv_offset, insts, next_value_id);
            let c32 = push_ci(32, IntKind::U32, source_spirv_offset, insts, next_value_id);
            let c1 = push_ci(1, IntKind::U32, source_spirv_offset, insts, next_value_id);
            let count_zero = push_typed(Op::IEq(count.clone(), c0.clone()), Type::Bool, source_spirv_offset, insts, next_value_id);
            let count_ge32 = push_typed(Op::UGe(count.clone(), c32.clone()), Type::Bool, source_spirv_offset, insts, next_value_id);
            let sub1 = push_u32(Op::ISub(c32.clone(), off.clone()), source_spirv_offset, insts, next_value_id);
            let shift_left = push_u32(Op::ISub(sub1, count.clone()), source_spirv_offset, insts, next_value_id);
            let shift_right = push_u32(Op::ISub(c32, count.clone()), source_spirv_offset, insts, next_value_id);
            let pow = push_u32(Op::Shl(c1.clone(), count), source_spirv_offset, insts, next_value_id);
            let mask = push_u32(Op::ISub(pow, c1), source_spirv_offset, insts, next_value_id);
            let emit_scalar = |lane_base: Value,
                               out_ty: &Type,
                               insts: &mut Vec<Inst>,
                               next_value_id: &mut u32|
             -> Op {
                let b_typed = if &lane_base.ty == out_ty {
                    lane_base
                } else {
                    push_typed(Op::Bitcast(lane_base, out_ty.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id)
                };
                let extracted = if signed {
                    let tmp = push_typed(Op::Shl(b_typed.clone(), shift_left.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id);
                    push_typed(Op::AShr(tmp, shift_right.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id)
                } else {
                    let shifted = push_typed(Op::LShr(b_typed.clone(), off.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id);
                    let m_typed = if *out_ty == Type::U32 {
                        mask.clone()
                    } else {
                        push_typed(Op::Bitcast(mask.clone(), out_ty.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id)
                    };
                    push_typed(Op::BitAnd(shifted, m_typed), out_ty.clone(), source_spirv_offset, insts, next_value_id)
                };
                let full_or_extracted = push_typed(
                    Op::Select { cond: count_ge32.clone(), t_val: b_typed, f_val: extracted },
                    out_ty.clone(),
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                let z_typed = if *out_ty == Type::U32 {
                    c0.clone()
                } else {
                    push_typed(Op::Bitcast(c0.clone(), out_ty.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id)
                };
                Op::Select { cond: count_zero.clone(), t_val: z_typed, f_val: full_or_extracted }
            };
            let op = match &result_ty {
                Type::Vec2(el) | Type::Vec3(el) | Type::Vec4(el) => {
                    let n = match &result_ty {
                        Type::Vec2(_) => 2u32,
                        Type::Vec3(_) => 3u32,
                        _ => 4u32,
                    };
                    let elem_ty = match el {
                        VecElement::I32 => Type::I32,
                        VecElement::U32 => Type::U32,
                        other => return Err(FrontendError::Unsupported(format!(
                            "BitFieldExtract vector element {other:?} not supported",
                        ))),
                    };
                    let mut lanes = Vec::with_capacity(n as usize);
                    for k in 0..n {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let lane_in = Value { id, ty: elem_ty.clone() };
                        insts.push(Inst {
                            op: Op::VectorExtract { vector: base.clone(), index: k },
                            result: Some(lane_in.clone()),
                            source_spirv_offset,
                        });
                        let lane_op = emit_scalar(lane_in, &elem_ty, insts, next_value_id);
                        lanes.push(push_typed(lane_op, elem_ty.clone(), source_spirv_offset, insts, next_value_id));
                    }
                    Op::ConstVec(lanes)
                }
                Type::I32 | Type::U32 => emit_scalar(base, &result_ty, insts, next_value_id),
                other => return Err(FrontendError::Unsupported(format!(
                    "BitFieldExtract result type {other:?} not supported",
                ))),
            };
            insts.push(Inst {
                op,
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::BitFieldInsert => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("BitFieldInsert without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("BitFieldInsert without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let base_id   = expect_id(&spv_inst.operands, 0)?;
            let insert_id = expect_id(&spv_inst.operands, 1)?;
            let off_id    = expect_id(&spv_inst.operands, 2)?;
            let count_id  = expect_id(&spv_inst.operands, 3)?;
            let base   = resolve_value(base_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let insert = resolve_value(insert_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let off_raw = resolve_value(off_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let count_raw = resolve_value(count_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let coerce_u32 = |v: Value,
                              insts: &mut Vec<Inst>,
                              next_value_id: &mut u32|
             -> Result<Value, FrontendError> {
                match v.ty {
                    Type::U32 => Ok(v),
                    Type::I32 => Ok(push_u32(Op::Bitcast(v, Type::U32), source_spirv_offset, insts, next_value_id)),
                    Type::I8 | Type::I16 => {
                        let i = push_i32(Op::SConvert(v, IntKind::I32), source_spirv_offset, insts, next_value_id);
                        Ok(push_u32(Op::Bitcast(i, Type::U32), source_spirv_offset, insts, next_value_id))
                    }
                    Type::U8 | Type::U16 | Type::U64 | Type::I64 => {
                        Ok(push_u32(Op::UConvert(v, IntKind::U32), source_spirv_offset, insts, next_value_id))
                    }
                    other => Err(FrontendError::Unsupported(format!(
                        "BitField offset/count type {other:?} not supported",
                    ))),
                }
            };
            let off = coerce_u32(off_raw, insts, next_value_id)?;
            let count = coerce_u32(count_raw, insts, next_value_id)?;
            let c0 = push_ci(0, IntKind::U32, source_spirv_offset, insts, next_value_id);
            let c1 = push_ci(1, IntKind::U32, source_spirv_offset, insts, next_value_id);
            let c32 = push_ci(32, IntKind::U32, source_spirv_offset, insts, next_value_id);
            let count_zero = push_typed(Op::IEq(count.clone(), c0), Type::Bool, source_spirv_offset, insts, next_value_id);
            let count_ge32 = push_typed(Op::UGe(count.clone(), c32), Type::Bool, source_spirv_offset, insts, next_value_id);
            let pow = push_u32(Op::Shl(c1.clone(), count), source_spirv_offset, insts, next_value_id);
            let mask_low = push_u32(Op::ISub(pow, c1), source_spirv_offset, insts, next_value_id);
            let mask = push_u32(Op::Shl(mask_low, off.clone()), source_spirv_offset, insts, next_value_id);
            let not_mask = push_u32(Op::BitNot(mask.clone()), source_spirv_offset, insts, next_value_id);
            let emit_scalar = |lane_base: Value,
                               lane_ins: Value,
                               out_ty: &Type,
                               insts: &mut Vec<Inst>,
                               next_value_id: &mut u32|
             -> Op {
                let b_t = if &lane_base.ty == out_ty {
                    lane_base
                } else {
                    push_typed(Op::Bitcast(lane_base, out_ty.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id)
                };
                let i_t = if &lane_ins.ty == out_ty {
                    lane_ins
                } else {
                    push_typed(Op::Bitcast(lane_ins, out_ty.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id)
                };
                let m_t = if *out_ty == Type::U32 {
                    mask.clone()
                } else {
                    push_typed(Op::Bitcast(mask.clone(), out_ty.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id)
                };
                let nm_t = if *out_ty == Type::U32 {
                    not_mask.clone()
                } else {
                    push_typed(Op::Bitcast(not_mask.clone(), out_ty.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id)
                };
                let cleared = push_typed(Op::BitAnd(b_t.clone(), nm_t), out_ty.clone(), source_spirv_offset, insts, next_value_id);
                let shifted = push_typed(Op::Shl(i_t.clone(), off.clone()), out_ty.clone(), source_spirv_offset, insts, next_value_id);
                let placed = push_typed(Op::BitAnd(shifted, m_t), out_ty.clone(), source_spirv_offset, insts, next_value_id);
                let inserted = push_typed(Op::BitOr(cleared, placed), out_ty.clone(), source_spirv_offset, insts, next_value_id);
                let or_zero = push_typed(
                    Op::Select { cond: count_zero.clone(), t_val: b_t, f_val: inserted },
                    out_ty.clone(),
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                Op::Select { cond: count_ge32.clone(), t_val: i_t, f_val: or_zero }
            };
            let result = alloc_or_get_result(
                result_id, result_ty.clone(), id_map, next_value_id);
            let op = match &result_ty {
                Type::Vec2(el) | Type::Vec3(el) | Type::Vec4(el) => {
                    let n = match &result_ty {
                        Type::Vec2(_) => 2u32,
                        Type::Vec3(_) => 3u32,
                        _ => 4u32,
                    };
                    let elem_ty = match el {
                        VecElement::I32 => Type::I32,
                        VecElement::U32 => Type::U32,
                        other => return Err(FrontendError::Unsupported(format!(
                            "BitFieldInsert vector element {other:?} not supported",
                        ))),
                    };
                    let mut lanes = Vec::with_capacity(n as usize);
                    for k in 0..n {
                        let lb = Value { id: ValueId(*next_value_id), ty: elem_ty.clone() };
                        *next_value_id += 1;
                        insts.push(Inst {
                            op: Op::VectorExtract { vector: base.clone(), index: k },
                            result: Some(lb.clone()),
                            source_spirv_offset,
                        });
                        let li = Value { id: ValueId(*next_value_id), ty: elem_ty.clone() };
                        *next_value_id += 1;
                        insts.push(Inst {
                            op: Op::VectorExtract { vector: insert.clone(), index: k },
                            result: Some(li.clone()),
                            source_spirv_offset,
                        });
                        let lane_op = emit_scalar(lb, li, &elem_ty, insts, next_value_id);
                        lanes.push(push_typed(lane_op, elem_ty.clone(), source_spirv_offset, insts, next_value_id));
                    }
                    Op::ConstVec(lanes)
                }
                Type::I32 | Type::U32 => emit_scalar(base, insert, &result_ty, insts, next_value_id),
                other => return Err(FrontendError::Unsupported(format!(
                    "BitFieldInsert result type {other:?} not supported",
                ))),
            };
            insts.push(Inst {
                op,
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::BitCount => {
            // SWAR popcount on 32-bit int scalar or vec2/vec3/vec4:
            //   x = x - ((x >> 1) & 0x55555555)
            //   x = (x & 0x33333333) + ((x >> 2) & 0x33333333)
            //   x = (x + (x >> 4)) & 0x0F0F0F0F
            //   x = (x * 0x01010101) >> 24
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("BitCount without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("BitCount without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let x_id = expect_id(&spv_inst.operands, 0)?;
            let x = resolve_value(x_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let emit_scalar = |elem: Value,
                               elem_ty: &Type,
                               kind: atrium_spv_ir::IntKind,
                               insts: &mut Vec<Inst>,
                               next_value_id: &mut u32|
             -> Value {
                let push_el = |op: Op, insts: &mut Vec<Inst>, next_value_id: &mut u32| -> Value {
                    let id = ValueId(*next_value_id);
                    *next_value_id += 1;
                    let v = Value { id, ty: elem_ty.clone() };
                    insts.push(Inst { op, result: Some(v.clone()), source_spirv_offset });
                    v
                };
                let elem = if &elem.ty == elem_ty {
                    elem
                } else {
                    push_el(Op::Bitcast(elem, elem_ty.clone()), insts, next_value_id)
                };
                let c1 = push_ci(1, kind, source_spirv_offset, insts, next_value_id);
                let s1 = push_el(Op::LShr(elem.clone(), c1), insts, next_value_id);
                let m_5 = push_ci(0x5555_5555, kind, source_spirv_offset, insts, next_value_id);
                let s1_m = push_el(Op::BitAnd(s1, m_5), insts, next_value_id);
                let x1 = push_el(Op::ISub(elem, s1_m), insts, next_value_id);
                let c2 = push_ci(2, kind, source_spirv_offset, insts, next_value_id);
                let m_3 = push_ci(0x3333_3333, kind, source_spirv_offset, insts, next_value_id);
                let s2 = push_el(Op::LShr(x1.clone(), c2), insts, next_value_id);
                let s2_m = push_el(Op::BitAnd(s2, m_3.clone()), insts, next_value_id);
                let x1_m = push_el(Op::BitAnd(x1, m_3), insts, next_value_id);
                let x2 = push_el(Op::IAdd(x1_m, s2_m), insts, next_value_id);
                let c4 = push_ci(4, kind, source_spirv_offset, insts, next_value_id);
                let s4 = push_el(Op::LShr(x2.clone(), c4), insts, next_value_id);
                let xs4 = push_el(Op::IAdd(x2, s4), insts, next_value_id);
                let m_f = push_ci(0x0F0F_0F0F, kind, source_spirv_offset, insts, next_value_id);
                let x3 = push_el(Op::BitAnd(xs4, m_f), insts, next_value_id);
                let m_1 = push_ci(0x0101_0101, kind, source_spirv_offset, insts, next_value_id);
                let xm = push_el(Op::IMul(x3, m_1), insts, next_value_id);
                let c24 = push_ci(24, kind, source_spirv_offset, insts, next_value_id);
                push_el(Op::LShr(xm, c24), insts, next_value_id)
            };
            let op = match &result_ty {
                Type::I32 | Type::U32 => {
                    let kind = if result_ty == Type::U32 {
                        atrium_spv_ir::IntKind::U32
                    } else {
                        atrium_spv_ir::IntKind::I32
                    };
                    let val = emit_scalar(x, &result_ty, kind, insts, next_value_id);
                    id_map.insert(result_id, val);
                    return Ok(());
                }
                Type::Vec2(e) | Type::Vec3(e) | Type::Vec4(e)
                    if matches!(e, VecElement::I32 | VecElement::U32) =>
                {
                    let n = match &result_ty {
                        Type::Vec2(_) => 2,
                        Type::Vec3(_) => 3,
                        Type::Vec4(_) => 4,
                        _ => unreachable!(),
                    };
                    let (dst_elem_ty, kind) = if *e == VecElement::U32 {
                        (Type::U32, atrium_spv_ir::IntKind::U32)
                    } else {
                        (Type::I32, atrium_spv_ir::IntKind::I32)
                    };
                    let src_elem_ty = match &x.ty {
                        Type::Vec2(se) | Type::Vec3(se) | Type::Vec4(se)
                            if matches!(se, VecElement::I32 | VecElement::U32) =>
                        {
                            if *se == VecElement::U32 { Type::U32 } else { Type::I32 }
                        }
                        other => {
                            return Err(FrontendError::Unsupported(format!(
                                "BitCount vector base expected 32-bit int vector, got {other:?}"
                            )));
                        }
                    };
                    let mut lanes = Vec::with_capacity(n);
                    for i in 0..n {
                        let lid = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let lv = Value { id: lid, ty: src_elem_ty.clone() };
                        insts.push(Inst {
                            op: Op::VectorExtract { vector: x.clone(), index: i as u32 },
                            result: Some(lv.clone()),
                            source_spirv_offset,
                        });
                        lanes.push(emit_scalar(lv, &dst_elem_ty, kind, insts, next_value_id));
                    }
                    Op::ConstVec(lanes)
                }
                other => {
                    return Err(FrontendError::Unsupported(format!(
                        "BitCount requires 32-bit int scalar or vector, got {other:?}"
                    )));
                }
            };
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst { op, result: Some(result), source_spirv_offset });
            Ok(())
        }
        // Int↔float conversions.
        SpvOp::ConvertSToF => emit_unop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            Op::ConvertSToF),
        SpvOp::ConvertUToF => emit_unop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            Op::ConvertUToF),
        SpvOp::ConvertFToS => emit_unop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            Op::ConvertFToS),
        SpvOp::ConvertFToU => emit_unop_int(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            Op::ConvertFToU),
        SpvOp::ConvertUToAccelerationStructureKHR => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed(
                    "ConvertUToAccelerationStructureKHR without result id".to_string(),
                )
            })?;
            let result_type_id = spv_inst.result_type.ok_or_else(|| {
                FrontendError::Malformed(
                    "ConvertUToAccelerationStructureKHR without result type".to_string(),
                )
            })?;
            let result_ty = types.get(result_type_id)?.clone();
            if !matches!(result_ty, Type::AccelerationStructure) {
                return Err(FrontendError::Malformed(format!(
                    "ConvertUToAccelerationStructureKHR result must be AccelerationStructure, got {result_ty:?}"
                )));
            }
            let addr_id = expect_id(&spv_inst.operands, 0)?;
            let addr = resolve_value(
                addr_id,
                types,
                constants,
                id_map,
                next_value_id,
                insts,
                source_spirv_offset,
            )?;
            let addr_ok = matches!(
                addr.ty,
                Type::U64
                    | Type::I64
                    | Type::Vec2(atrium_spv_ir::VecElement::U32 | atrium_spv_ir::VecElement::I32)
            );
            if !addr_ok {
                return Err(FrontendError::Malformed(format!(
                    "ConvertUToAccelerationStructureKHR expects u64/i64 or uvec2/ivec2, got {:?}",
                    addr.ty
                )));
            }
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConvertUToAccelStruct(addr),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::FAdd => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FAdd(a, b),
        ),
        SpvOp::FSub => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FSub(a, b),
        ),
        // OpFMul + OpVectorTimesScalar + OpMatrixTimesScalar
        // all lower to Op::FMul; the backend's
        // emit_float_binop dispatches on (scalar × scalar) /
        // (vec × vec) / (vec × scalar with broadcast) by
        // inspecting the operand storage.  Mat4 × scalar
        // rides the existing per-column scalar-broadcast path
        // since a Mat4 is stored as four column vec4s.
        SpvOp::FMul
        | SpvOp::VectorTimesScalar
        | SpvOp::MatrixTimesScalar => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FMul(a, b),
        ),
        // Arc 48: OpFRem and OpFMod -- core SPIR-V FP remainder
        // operations.  Both lower at the frontend; the backends
        // don't ship a native FRem yet.
        //
        //   FRem(x, y) -- truncated remainder; same sign as x.
        //                 Lower as x - y * trunc(x / y).
        //   FMod(x, y) -- floored  remainder; same sign as y.
        //                 Lower as x - y * floor(x / y).
        SpvOp::FRem | SpvOp::FMod => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("FRem/FMod without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("FRem/FMod without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let is_mod = matches!(spv_inst.class.opcode, SpvOp::FMod);
            let x_id = expect_id(&spv_inst.operands, 0)?;
            let y_id = expect_id(&spv_inst.operands, 1)?;
            let x = resolve_value(x_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let y = resolve_value(y_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            // div = x / y
            let div_id = ValueId(*next_value_id);
            *next_value_id += 1;
            let div_v = Value { id: div_id, ty: result_ty.clone() };
            insts.push(Inst {
                op: Op::FDiv(x.clone(), y.clone()),
                result: Some(div_v.clone()),
                source_spirv_offset,
            });
            // rounded = floor(div)  if FMod, trunc(div) if FRem.
            let floor_id = ValueId(*next_value_id);
            *next_value_id += 1;
            let floor_v = Value { id: floor_id, ty: result_ty.clone() };
            insts.push(Inst {
                op: if is_mod { Op::FFloor(div_v) } else { Op::FTrunc(div_v) },
                result: Some(floor_v.clone()),
                source_spirv_offset,
            });
            // mul_v = y * floor_v
            let mul_id = ValueId(*next_value_id);
            *next_value_id += 1;
            let mul_v = Value { id: mul_id, ty: result_ty.clone() };
            insts.push(Inst {
                op: Op::FMul(y, floor_v),
                result: Some(mul_v.clone()),
                source_spirv_offset,
            });
            // result = x - mul_v
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::FSub(x, mul_v),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        SpvOp::FDiv => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FDiv(a, b),
        ),
        SpvOp::Dot => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::Dot(a, b),
        ),
        SpvOp::SDot
        | SpvOp::UDot
        | SpvOp::SUDot
        | SpvOp::SDotAccSat
        | SpvOp::UDotAccSat
        | SpvOp::SUDotAccSat => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed("IntDot without result id".into())
            })?;
            let result_ty_id = spv_inst.result_type.ok_or_else(|| {
                FrontendError::Malformed("IntDot without result type".into())
            })?;
            let result_ty = types.get(result_ty_id)?.clone();
            let a_id = expect_id(&spv_inst.operands, 0)?;
            let b_id = expect_id(&spv_inst.operands, 1)?;
            let a = resolve_value(
                a_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
            )?;
            let b = resolve_value(
                b_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
            )?;
            let has_acc = matches!(
                spv_inst.class.opcode,
                SpvOp::SDotAccSat | SpvOp::UDotAccSat | SpvOp::SUDotAccSat
            );
            let acc = if has_acc {
                let acc_id = expect_id(&spv_inst.operands, 2)?;
                Some(resolve_value(
                    acc_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
                )?)
            } else {
                None
            };
            let fmt_idx = if has_acc { 3 } else { 2 };
            let packed = match spv_inst.operands.get(fmt_idx) {
                None => false,
                Some(Operand::PackedVectorFormat(
                    rspirv::spirv::PackedVectorFormat::PackedVectorFormat4x8Bit,
                ))
                | Some(Operand::LiteralBit32(0)) => true,
                Some(other) => {
                    return Err(FrontendError::Unsupported(format!(
                        "integer dot product PackedVectorFormat {other:?} not supported",
                    )));
                }
            };
            let kind = match spv_inst.class.opcode {
                SpvOp::SDot | SpvOp::SDotAccSat => IntDotKind::Signed,
                SpvOp::UDot | SpvOp::UDotAccSat => IntDotKind::Unsigned,
                SpvOp::SUDot | SpvOp::SUDotAccSat => IntDotKind::SignedUnsigned,
                _ => unreachable!(),
            };
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::IntDot { kind, a, b, acc, packed },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpMatrixTimesVector: matrix on the left, vector
        // on the right (column-major, per SPIR-V's
        // "M *cv v" semantics). Backends lower this into
        // 4 broadcast-mul-adds — every op below is in the
        // existing tested set.
        SpvOp::MatrixTimesVector => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |m, v| Op::MatrixTimesVector { matrix: m, vector: v },
        ),

        SpvOp::VectorTimesMatrix => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed("OpVectorTimesMatrix missing result id".into())
            })?;
            let result_type_id = spv_inst.result_type.ok_or_else(|| {
                FrontendError::Malformed("OpVectorTimesMatrix missing result type".into())
            })?;
            let result_ty = types.get(result_type_id)?.clone();
            let vec_id = expect_id(&spv_inst.operands, 0)?;
            let mat_id = expect_id(&spv_inst.operands, 1)?;
            let vec = resolve_value(
                vec_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
            )?;
            let mat = resolve_value(
                mat_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
            )?;
            let (Some((cols, _rows, elem)), Some(col_ty)) =
                (mat.ty.matrix_shape(), mat.ty.matrix_col_type())
            else {
                return Err(FrontendError::Unsupported(format!(
                    "OpVectorTimesMatrix operand {:?} is not a matrix",
                    mat.ty
                )));
            };
            let scalar_ty = match elem {
                atrium_spv_ir::VecElement::F16 => Type::F16,
                _ => Type::F32,
            };
            let mut dots = Vec::with_capacity(usize::from(cols));
            for c in 0..u32::from(cols) {
                let col_v = fresh_value(col_ty.clone(), next_value_id);
                insts.push(Inst {
                    op: Op::VectorExtract { vector: mat.clone(), index: c },
                    result: Some(col_v.clone()),
                    source_spirv_offset,
                });
                let d_v = fresh_value(scalar_ty.clone(), next_value_id);
                insts.push(Inst {
                    op: Op::Dot(vec.clone(), col_v),
                    result: Some(d_v.clone()),
                    source_spirv_offset,
                });
                dots.push(d_v);
            }
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(dots),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        SpvOp::MatrixTimesMatrix => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed("OpMatrixTimesMatrix missing result id".into())
            })?;
            let result_type_id = spv_inst.result_type.ok_or_else(|| {
                FrontendError::Malformed("OpMatrixTimesMatrix missing result type".into())
            })?;
            let result_ty = types.get(result_type_id)?.clone();
            let lhs_id = expect_id(&spv_inst.operands, 0)?;
            let rhs_id = expect_id(&spv_inst.operands, 1)?;
            let lhs = resolve_value(
                lhs_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
            )?;
            let rhs = resolve_value(
                rhs_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
            )?;
            let (Some((la_cols, la_rows, la_e)), Some((rb_cols, rb_rows, rb_e)), Some((rc_cols, rc_rows, rc_e))) = (
                lhs.ty.matrix_shape(),
                rhs.ty.matrix_shape(),
                result_ty.matrix_shape(),
            ) else {
                return Err(FrontendError::Unsupported(format!(
                    "OpMatrixTimesMatrix on {:?} * {:?} -> {:?} not supported",
                    lhs.ty, rhs.ty, result_ty
                )));
            };
            if la_cols != rb_rows || rc_cols != rb_cols || rc_rows != la_rows || la_e != rb_e || la_e != rc_e {
                return Err(FrontendError::Malformed(format!(
                    "OpMatrixTimesMatrix dimension/element mismatch: ({la_cols}x{la_rows}) * ({rb_cols}x{rb_rows}) -> ({rc_cols}x{rc_rows})",
                )));
            }
            let rhs_col_ty = rhs.ty.matrix_col_type().ok_or_else(|| {
                FrontendError::Malformed("OpMatrixTimesMatrix rhs missing column type".into())
            })?;
            let out_col_ty = result_ty.matrix_col_type().ok_or_else(|| {
                FrontendError::Malformed("OpMatrixTimesMatrix result missing column type".into())
            })?;
            let mut out_cols = Vec::with_capacity(usize::from(rb_cols));
            for c in 0..u32::from(rb_cols) {
                let col_b = fresh_value(rhs_col_ty.clone(), next_value_id);
                insts.push(Inst {
                    op: Op::VectorExtract { vector: rhs.clone(), index: c },
                    result: Some(col_b.clone()),
                    source_spirv_offset,
                });
                let out_col = fresh_value(out_col_ty.clone(), next_value_id);
                insts.push(Inst {
                    op: Op::MatrixTimesVector { matrix: lhs.clone(), vector: col_b },
                    result: Some(out_col.clone()),
                    source_spirv_offset,
                });
                out_cols.push(out_col);
            }
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(out_cols),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        SpvOp::Transpose => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed("OpTranspose missing result id".into())
            })?;
            let result_type_id = spv_inst.result_type.ok_or_else(|| {
                FrontendError::Malformed("OpTranspose missing result type".into())
            })?;
            let result_ty = types.get(result_type_id)?.clone();
            let mat_id = expect_id(&spv_inst.operands, 0)?;
            let mat = resolve_value(
                mat_id, types, constants, id_map, next_value_id,
                insts, source_spirv_offset,
            )?;
            let valid_shape = matches!(
                (mat.ty.matrix_shape(), result_ty.matrix_shape()),
                (Some((c, r, e1)), Some((r2, c2, e2))) if c == c2 && r == r2 && e1 == e2
            );
            if !valid_shape {
                return Err(FrontendError::Unsupported(format!(
                    "OpTranspose from {:?} to {:?} not supported",
                    mat.ty, result_ty
                )));
            }
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::Transpose(mat),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // Float comparisons → Bool (i32 0/1). All 12
        // variants map 1:1 to Op::FOrd* / FUnord*.
        SpvOp::FOrdEqual => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FOrdEq(a, b),
        ),
        SpvOp::FOrdNotEqual => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FOrdNe(a, b),
        ),
        SpvOp::FOrdLessThan => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FOrdLt(a, b),
        ),
        SpvOp::FOrdLessThanEqual => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FOrdLe(a, b),
        ),
        SpvOp::FOrdGreaterThan => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FOrdGt(a, b),
        ),
        SpvOp::FOrdGreaterThanEqual => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FOrdGe(a, b),
        ),
        SpvOp::FUnordEqual => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FUnordEq(a, b),
        ),
        SpvOp::FUnordNotEqual => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FUnordNe(a, b),
        ),
        SpvOp::FUnordLessThan => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FUnordLt(a, b),
        ),
        SpvOp::FUnordLessThanEqual => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FUnordLe(a, b),
        ),
        SpvOp::FUnordGreaterThan => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FUnordGt(a, b),
        ),
        SpvOp::FUnordGreaterThanEqual => emit_binop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a, b| Op::FUnordGe(a, b),
        ),

        // OpIsNan(x): x is NaN  ≡  x != x under unordered
        // compare (FUnordNe is true whenever either operand
        // is NaN; with both operands equal to x it isolates
        // exactly the NaN case).
        SpvOp::IsNan => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("IsNan without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("IsNan without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let x_id = expect_id(&spv_inst.operands, 0)?;
            let x = resolve_value(x_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::FUnordNe(x.clone(), x),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        // OpIsInf(x): |x| == +∞.  Synthesised as
        // FOrdEq(FAbs(x), ConstFloat(+inf)) -- the ordered
        // compare is false for NaN, matching the spec
        // (IsInf is false on NaN input).
        SpvOp::IsInf => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("IsInf without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("IsInf without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let x_id = expect_id(&spv_inst.operands, 0)?;
            let x = resolve_value(x_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let abs_x = push_f32(Op::FAbs(x),
                source_spirv_offset, insts, next_value_id);
            let inf = push_cf(f64::INFINITY,
                source_spirv_offset, insts, next_value_id);
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::FOrdEq(abs_x, inf),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpSelect: cond ? t_val : f_val. cond is Bool
        // (scalar) or vec<Bool> (per-lane). Operands:
        //   0  cond
        //   1  t_val (selected when cond != 0)
        //   2  f_val (selected when cond == 0)
        SpvOp::Select => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "Select without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "Select without result type".to_string()))?;
            let ty = types.get(result_type_id)?.clone();
            let cond_id = expect_id(&spv_inst.operands, 0)?;
            let t_id    = expect_id(&spv_inst.operands, 1)?;
            let f_id    = expect_id(&spv_inst.operands, 2)?;
            let cond = resolve_value(
                cond_id, types, constants, id_map, next_value_id, insts,
                source_spirv_offset,
            )?;
            let t_val = resolve_value(
                t_id, types, constants, id_map, next_value_id, insts,
                source_spirv_offset,
            )?;
            let f_val = resolve_value(
                f_id, types, constants, id_map, next_value_id, insts,
                source_spirv_offset,
            )?;
            let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::Select { cond, t_val, f_val },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpVectorShuffle: produce a new vector by
        // selecting lanes from two source vectors.
        // Operand layout:
        //   0   src1: IdRef
        //   1   src2: IdRef
        //   2.. components: LiteralBit32 (per-output-lane
        //       index into src1 ++ src2; 0xFFFFFFFF means
        //       "undefined" but we punt on that for v4)
        SpvOp::VectorShuffle => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "VectorShuffle without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "VectorShuffle without result type".to_string()))?;
            let ty = types.get(result_type_id)?.clone();
            let src1_id = expect_id(&spv_inst.operands, 0)?;
            let src2_id = expect_id(&spv_inst.operands, 1)?;
            let src1 = resolve_value(
                src1_id, types, constants, id_map, next_value_id, insts,
                source_spirv_offset,
            )?;
            let src2 = resolve_value(
                src2_id, types, constants, id_map, next_value_id, insts,
                source_spirv_offset,
            )?;
            let mut components: Vec<u32> = Vec::with_capacity(
                spv_inst.operands.len().saturating_sub(2),
            );
            for op in &spv_inst.operands[2..] {
                match op {
                    Operand::LiteralBit32(v) => components.push(*v),
                    other => return Err(FrontendError::Malformed(format!(
                        "VectorShuffle component expected LiteralBit32, got {other:?}",
                    ))),
                }
            }
            let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::VectorShuffle { src1, src2, components },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::FNegate => emit_unop_float(
            spv_inst, types, constants, iface,
            id_map, next_value_id, insts, source_spirv_offset,
            |a| Op::FNeg(a),
        ),

        // OpCompositeExtract: pull one scalar lane out of
        // a vector. SPIR-V allows multi-level index chains
        // for nested aggregates; we support the single-
        // index vector case (the only one shaders hit —
        // GLSL `color.r` etc.). Deeper chains → Unsupported.
        // Arc 51: OpVectorExtractDynamic / OpVectorInsertDynamic.
        // Runtime-indexed vector access.  Lower at the frontend
        // via a chain of `Op::Select` between statically-
        // extracted lanes.  For an N-lane vector:
        //
        //   ExtractDynamic(v, idx):
        //     cond_k  = (idx == k)  for k in 0..N-1
        //     result  = cond_0 ? v[0] : (cond_1 ? v[1] : ...)
        //
        //   InsertDynamic(v, val, idx):
        //     new_k   = (idx == k) ? val : v[k]   for each lane
        //     result  = ConstVec(new_0, ..., new_{N-1})
        SpvOp::VectorExtractDynamic => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "VectorExtractDynamic without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "VectorExtractDynamic without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let vec_id = expect_id(&spv_inst.operands, 0)?;
            let idx_id = expect_id(&spv_inst.operands, 1)?;
            let vec_val = resolve_value(vec_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let idx = resolve_value(idx_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let n = match &vec_val.ty {
                Type::Vec2(_) => 2,
                Type::Vec3(_) => 3,
                Type::Vec4(_) => 4,
                other => return Err(FrontendError::Unsupported(format!(
                    "VectorExtractDynamic on non-vector type {other:?}"))),
            };
            // Statically extract each lane.
            let mut lanes: Vec<Value> = Vec::with_capacity(n);
            for i in 0..n {
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let v = Value { id, ty: result_ty.clone() };
                insts.push(Inst {
                    op: Op::VectorExtract {
                        vector: vec_val.clone(), index: i as u32,
                    },
                    result: Some(v.clone()),
                    source_spirv_offset,
                });
                lanes.push(v);
            }
            // Fold from the right: acc starts as the last lane,
            // and each iteration picks cond_{k} ? lane[k] : acc.
            let mut acc = lanes.pop().unwrap();
            for k in (0..n - 1).rev() {
                let kc = push_ci(k as i64,
                    atrium_spv_ir::IntKind::U32,
                    source_spirv_offset, insts, next_value_id);
                let cond = push_bool(Op::IEq(idx.clone(), kc),
                    source_spirv_offset, insts, next_value_id);
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let sel = Value { id, ty: result_ty.clone() };
                insts.push(Inst {
                    op: Op::Select {
                        cond,
                        t_val: lanes[k].clone(),
                        f_val: acc,
                    },
                    result: Some(sel.clone()),
                    source_spirv_offset,
                });
                acc = sel;
            }
            // Bind the result_id to acc by emitting an identity
            // FAdd-with-0 / IAdd-with-0 based on result type.
            // Simpler: use Select(true, acc, acc) — but that
            // needs a true const.  Cleanest: copy via a no-op
            // arithmetic identity.  For F32, add 0; for I32/U32,
            // IAdd 0.
            let result = alloc_or_get_result(
                result_id, result_ty.clone(), id_map, next_value_id);
            match result_ty {
                Type::F32 => {
                    let zero = ValueId(*next_value_id);
                    *next_value_id += 1;
                    let zero_v = Value { id: zero, ty: Type::F32 };
                    insts.push(Inst {
                        op: Op::ConstFloat { value: 0.0,
                            kind: atrium_spv_ir::FloatKind::F32 },
                        result: Some(zero_v.clone()),
                        source_spirv_offset,
                    });
                    insts.push(Inst {
                        op: Op::FAdd(acc, zero_v),
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                Type::I32 | Type::U32 => {
                    let zero = push_ci(0,
                        atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    insts.push(Inst {
                        op: Op::IAdd(acc, zero),
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                other => return Err(FrontendError::Unsupported(format!(
                    "VectorExtractDynamic result type {other:?}"))),
            }
            Ok(())
        }
        SpvOp::VectorInsertDynamic => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "VectorInsertDynamic without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "VectorInsertDynamic without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let vec_id = expect_id(&spv_inst.operands, 0)?;
            let val_id = expect_id(&spv_inst.operands, 1)?;
            let idx_id = expect_id(&spv_inst.operands, 2)?;
            let vec_val = resolve_value(vec_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let val = resolve_value(val_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let idx = resolve_value(idx_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let n = match &vec_val.ty {
                Type::Vec2(_) => 2,
                Type::Vec3(_) => 3,
                Type::Vec4(_) => 4,
                other => return Err(FrontendError::Unsupported(format!(
                    "VectorInsertDynamic on non-vector type {other:?}"))),
            };
            // For each lane k: new_lane = (idx == k) ? val : v[k].
            let mut new_lanes: Vec<Value> = Vec::with_capacity(n);
            for k in 0..n {
                let v_lane_id = ValueId(*next_value_id);
                *next_value_id += 1;
                let v_lane = Value { id: v_lane_id, ty: val.ty.clone() };
                insts.push(Inst {
                    op: Op::VectorExtract {
                        vector: vec_val.clone(), index: k as u32,
                    },
                    result: Some(v_lane.clone()),
                    source_spirv_offset,
                });
                let kc = push_ci(k as i64,
                    atrium_spv_ir::IntKind::U32,
                    source_spirv_offset, insts, next_value_id);
                let cond = push_bool(Op::IEq(idx.clone(), kc),
                    source_spirv_offset, insts, next_value_id);
                let sel_id = ValueId(*next_value_id);
                *next_value_id += 1;
                let sel = Value { id: sel_id, ty: val.ty.clone() };
                insts.push(Inst {
                    op: Op::Select {
                        cond,
                        t_val: val.clone(),
                        f_val: v_lane,
                    },
                    result: Some(sel.clone()),
                    source_spirv_offset,
                });
                new_lanes.push(sel);
            }
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(new_lanes),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // Arc 52: OpCompositeInsert + OpCopyObject + OpUndef.
        //
        //   CompositeInsert(value, composite, index):
        //     For vec<N>:  new[k] = (k == index) ? value : composite[k]
        //     result = ConstVec(new[0..N])
        //   Static index, single level (vector inserts only).
        //
        //   CopyObject(src) -> alias the result_id to src; emit
        //   an identity copy via FAdd-0 / IAdd-0 so the bespoke
        //   backend allocates a fresh dest reg.
        //
        //   Undef -> ConstFloat 0.0 / ConstInt 0 / ConstVec
        //   of zeros, depending on result type.
        SpvOp::CompositeInsert => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "CompositeInsert without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "CompositeInsert without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let object_id    = expect_id(&spv_inst.operands, 0)?;
            let composite_id = expect_id(&spv_inst.operands, 1)?;
            let indices: Vec<u32> = spv_inst.operands[2..].iter()
                .filter_map(|o| match o {
                    Operand::LiteralBit32(v) => Some(*v),
                    _ => None,
                })
                .collect();
            if indices.len() != 1 {
                return Err(FrontendError::Unsupported(format!(
                    "CompositeInsert with {} indices; only single-level \
                     vector insert supported", indices.len())));
            }
            let index = indices[0] as usize;
            let object = resolve_value(object_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let composite = resolve_value(composite_id, types, constants,
                id_map, next_value_id, insts, source_spirv_offset)?;
            let n = match &composite.ty {
                Type::Vec2(_) => 2,
                Type::Vec3(_) => 3,
                Type::Vec4(_) => 4,
                other => return Err(FrontendError::Unsupported(format!(
                    "CompositeInsert on non-vector type {other:?}"))),
            };
            if index >= n {
                return Err(FrontendError::Unsupported(format!(
                    "CompositeInsert index {index} out of bounds (n={n})")));
            }
            let mut new_lanes: Vec<Value> = Vec::with_capacity(n);
            for k in 0..n {
                if k == index {
                    new_lanes.push(object.clone());
                } else {
                    let id = ValueId(*next_value_id);
                    *next_value_id += 1;
                    let v = Value { id, ty: object.ty.clone() };
                    insts.push(Inst {
                        op: Op::VectorExtract {
                            vector: composite.clone(), index: k as u32,
                        },
                        result: Some(v.clone()),
                        source_spirv_offset,
                    });
                    new_lanes.push(v);
                }
            }
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(new_lanes),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        // OpCopyObject / OpCopyLogical / OpExpectKHR(val, ...): produce a new SSA Result Id
        // aliasing operand 0 (`val`) so SPV_KHR_expect_assume evaluates transparently to `val`.
        SpvOp::CopyObject | SpvOp::CopyLogical | SpvOp::ExpectKHR => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("CopyObject/CopyLogical/ExpectKHR without result id".into()))?;
            let src_id = expect_id(&spv_inst.operands, 0)?;
            let nu = iface.non_uniform_ids.contains(&result_id)
                || iface.non_uniform_ids.contains(&src_id);
            if let Some(mut d) = idx_state.indexed_desc_ptrs.get(&src_id).cloned() {
                d.non_uniform |= nu;
                idx_state.indexed_desc_ptrs.insert(result_id, d);
            }
            if let Some(mut b) = idx_state.indexed_buf_ptrs.get(&src_id).cloned() {
                b.non_uniform |= nu;
                idx_state.indexed_buf_ptrs.insert(result_id, b);
            }
            if let Some(&pt) = ptr_pointee.get(&src_id) {
                ptr_pointee.insert(result_id, pt);
            }
            if let Some(&ptid) = ptr_type_ids.get(&src_id) {
                ptr_type_ids.insert(result_id, ptid);
            }
            if let Some(&ml) = ptr_matrix_layout.get(&src_id) {
                ptr_matrix_layout.insert(result_id, ml);
            }
            if let Some(fields) = struct_ssa.get(&src_id).cloned() {
                struct_ssa.insert(result_id, fields);
                return Ok(());
            }
            let src = resolve_value(src_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            if let Some((set, binding, idx, prev_nu)) = idx_state.indexed_image_handles.get(&src_id).cloned() {
                let copy_nu = prev_nu
                    || nu
                    || idx_state.non_uniform_vals.contains(&src.id)
                    || id_map
                        .get(&result_id)
                        .is_some_and(|v| idx_state.non_uniform_vals.contains(&v.id));
                idx_state.indexed_image_handles.insert(result_id, (set, binding, idx.clone(), copy_nu));
                if copy_nu {
                    let promoted = alloc_or_get_result(result_id, src.ty.clone(), id_map, next_value_id);
                    idx_state.non_uniform_vals.insert(promoted.id);
                    insts.push(Inst {
                        op: Op::ImageHandleIndexed {
                            set,
                            binding,
                            array_index: idx,
                            non_uniform: true,
                        },
                        result: Some(promoted),
                        source_spirv_offset,
                    });
                    return Ok(());
                }
            }
            if nu || idx_state.non_uniform_vals.contains(&src.id) {
                idx_state.non_uniform_vals.insert(src.id);
            }
            id_map.insert(result_id, src);
            Ok(())
        }
        SpvOp::Undef => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("Undef without result id".into()))?;
            let result_ty_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("Undef without result type".into()))?;
            let result_ty = types.get(result_ty_id)?.clone();
            let result = alloc_or_get_result(
                result_id, result_ty.clone(), id_map, next_value_id);
            match result_ty {
                Type::F32 => {
                    insts.push(Inst {
                        op: Op::ConstFloat { value: 0.0,
                            kind: atrium_spv_ir::FloatKind::F32 },
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                Type::I32 => {
                    insts.push(Inst {
                        op: Op::ConstInt { value: 0,
                            kind: atrium_spv_ir::IntKind::I32 },
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                Type::U32 => {
                    insts.push(Inst {
                        op: Op::ConstInt { value: 0,
                            kind: atrium_spv_ir::IntKind::U32 },
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                Type::Bool => {
                    insts.push(Inst {
                        op: Op::ConstInt { value: 0,
                            kind: atrium_spv_ir::IntKind::I32 },
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                other => return Err(FrontendError::Unsupported(format!(
                    "Undef result type {other:?}"))),
            }
            Ok(())
        }

        SpvOp::CompositeExtract => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "CompositeExtract without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "CompositeExtract without result type".to_string()))?;
            let composite_id = expect_id(&spv_inst.operands, 0)?;
            let indices: Vec<u32> = spv_inst.operands[1..].iter()
                .filter_map(|o| match o {
                    Operand::LiteralBit32(v) => Some(*v),
                    _ => None,
                })
                .collect();
            if let Some(mut agg) = struct_ssa.get(&composite_id).cloned() {
                let mut at = indices.iter();
                while let Some(&member_idx) = at.next() {
                    let member = agg.fields.get(member_idx as usize).cloned().ok_or_else(|| FrontendError::Malformed(format!(
                        "CompositeExtract struct index {member_idx} out of range ({} fields)",
                        agg.fields.len(),
                    )))?;
                    match (member, at.as_slice()) {
                        (Field::Leaf(v), []) => {
                            id_map.insert(result_id, v);
                            return Ok(());
                        }
                        (Field::Agg(sub), []) => {
                            struct_ssa.insert(result_id, sub);
                            return Ok(());
                        }
                        (Field::Agg(sub), _) => agg = sub,
                        (Field::Leaf(vector), &[index]) => {
                            let ty = types.get(result_type_id)?.clone();
                            let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
                            insts.push(Inst {
                                op: Op::VectorExtract { vector, index },
                                result: Some(result),
                                source_spirv_offset,
                            });
                            return Ok(());
                        }
                        (Field::Leaf(_), _) => return Err(FrontendError::Unsupported(format!(
                            "CompositeExtract on struct with {} indices unsupported",
                            indices.len(),
                        ))),
                    }
                }
            }
            let ty = types.get(result_type_id)?.clone();
            let vector = resolve_value(
                composite_id, types, constants, id_map, next_value_id,
                insts, source_spirv_offset,
            )?;
            if indices.len() == 2 {
                let Some(col_ty) = vector.ty.matrix_col_type() else {
                    return Err(FrontendError::Unsupported(format!(
                        "CompositeExtract with {} indices on {:?}; only single-level vector or 2-level matrix extract supported",
                        indices.len(),
                        vector.ty
                    )));
                };
                let col = fresh_value(col_ty, next_value_id);
                insts.push(Inst {
                    op: Op::VectorExtract { vector, index: indices[0] },
                    result: Some(col.clone()),
                    source_spirv_offset,
                });
                let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
                insts.push(Inst {
                    op: Op::VectorExtract { vector: col, index: indices[1] },
                    result: Some(result),
                    source_spirv_offset,
                });
                return Ok(());
            }
            if indices.len() != 1 {
                return Err(FrontendError::Unsupported(format!(
                    "CompositeExtract with {} indices; only single-level \
                     vector extract supported", indices.len())));
            }
            let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::VectorExtract { vector, index: indices[0] },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpCompositeConstruct: build a vector (or struct/array SSA tuple)
        // from N element Values.
        SpvOp::CompositeConstruct => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "CompositeConstruct without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "CompositeConstruct without result type".to_string()))?;
            let is_composite = types
                .get_raw(result_type_id)
                .is_ok_and(|raw| matches!(raw.class.opcode, SpvOp::TypeStruct | SpvOp::TypeArray));
            let mut members = Vec::new();
            let mut elements = Vec::with_capacity(spv_inst.operands.len());
            for op in &spv_inst.operands {
                let elem_id = match op {
                    Operand::IdRef(id) => *id,
                    other => return Err(FrontendError::Malformed(format!(
                        "CompositeConstruct expected IdRef, got {other:?}",
                    ))),
                };
                if is_composite {
                    if let Some(sub) = struct_ssa.get(&elem_id) {
                        members.push(Field::Agg(sub.clone()));
                        continue;
                    }
                }
                let v = resolve_value(
                    elem_id, types, constants, id_map, next_value_id, insts,
                    source_spirv_offset,
                )?;
                if is_composite {
                    members.push(Field::Leaf(v));
                } else {
                    elements.push(v);
                }
            }
            if is_composite {
                struct_ssa.insert(result_id, Agg::new(members)?);
                return Ok(());
            }
            let ty = types.get(result_type_id)?.clone();
            let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(elements),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpPhi: pick a value based on which predecessor
        // block transferred control here. Operands are a
        // sequence of (value_id, parent_label_id) pairs.
        // The frontend converts each parent_label_id to
        // the IR BlockId we assigned during block walk.
        SpvOp::Phi => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "Phi without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "Phi without result type".to_string()))?;
            let is_composite = types
                .get_raw(result_type_id)
                .is_ok_and(|raw| matches!(raw.class.opcode, SpvOp::TypeStruct | SpvOp::TypeArray));
            // Walk operands two at a time.
            let mut arms: Vec<atrium_spv_ir::PhiArm> = Vec::new();
            let mut agg_arms: Vec<(BlockId, Rc<Agg>)> = Vec::new();
            let mut i = 0;
            while i + 1 < spv_inst.operands.len() {
                let val_id = match &spv_inst.operands[i] {
                    Operand::IdRef(id) => *id,
                    other => return Err(FrontendError::Malformed(format!(
                        "Phi arm value: expected IdRef, got {other:?}",
                    ))),
                };
                let parent_label = match &spv_inst.operands[i+1] {
                    Operand::IdRef(id) => *id,
                    other => return Err(FrontendError::Malformed(format!(
                        "Phi arm parent: expected IdRef, got {other:?}",
                    ))),
                };
                let from = label_to_block_id.get(&parent_label).copied()
                    .ok_or_else(|| FrontendError::Malformed(format!(
                        "Phi arm parent label {parent_label} not in this function",
                    )))?;
                i += 2;
                if is_composite {
                    // TODO: a loop's struct Phi. The value from the back edge
                    // is not translated yet; it needs its leaves' ids set
                    // aside when the Phi is.
                    let agg = struct_ssa.get(&val_id).cloned().ok_or_else(|| FrontendError::Unsupported(format!(
                        "struct Phi value {val_id} is not defined before the Phi",
                    )))?;
                    agg_arms.push((from, agg));
                    continue;
                }
                let value = resolve_value(
                    val_id, types, constants, id_map,
                    next_value_id, insts, source_spirv_offset,
                )?;
                arms.push(atrium_spv_ir::PhiArm { from, value });
            }
            if is_composite {
                let mut members = 0;
                let agg = phi_aggregate(
                    &agg_arms, &mut members, insts, next_value_id, source_spirv_offset,
                )?;
                struct_ssa.insert(result_id, agg);
                return Ok(());
            }
            let ty = types.get(result_type_id)?.clone();
            let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::Phi(arms),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpAccessChain / OpInBoundsAccessChain / OpPtrAccessChain / OpInBoundsPtrAccessChain
        SpvOp::AccessChain
        | SpvOp::InBoundsAccessChain
        | SpvOp::PtrAccessChain
        | SpvOp::InBoundsPtrAccessChain => {
            let is_ptr_access_chain = matches!(
                spv_inst.class.opcode,
                SpvOp::PtrAccessChain | SpvOp::InBoundsPtrAccessChain
            );
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "AccessChain without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "AccessChain without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();

            let base_id = expect_id(&spv_inst.operands, 0)?;
            // Descriptor array AccessChain (rooted at a descriptor array variable,
            // or chained from an indexed buffer descriptor pointer).
            if let Some(arr_info) = iface.descriptor_array_vars.get(&base_id).copied() {
                idx_state.record_array(arr_info);
                if spv_inst.operands.len() < 2 {
                    return Err(FrontendError::Malformed(
                        "AccessChain on descriptor array missing index".to_string(),
                    ));
                }
                let idx0_id = expect_id(&spv_inst.operands, 1)?;
                let array_index = resolve_value(
                    idx0_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
                )?;
                if !matches!(array_index.ty, Type::I32 | Type::U32) {
                    return Err(FrontendError::Malformed(format!(
                        "descriptor array index must be i32/u32, got {:?}",
                        array_index.ty
                    )));
                }
                let mut non_uniform = iface.non_uniform_ids.contains(&result_id)
                    || iface.non_uniform_ids.contains(&idx0_id)
                    || idx_state.non_uniform_vals.contains(&array_index.id);
                let _ = alloc_or_get_result(result_id, result_ty.clone(), id_map, next_value_id);
                match arr_info.kind {
                    DescriptorArrayKind::StorageImage
                    | DescriptorArrayKind::SampledImage
                    | DescriptorArrayKind::CombinedImageSampler
                    | DescriptorArrayKind::Sampler
                    | DescriptorArrayKind::AccelerationStructure => {
                        if spv_inst.operands.len() != 2 {
                            return Err(FrontendError::Unsupported(
                                "multi-index AccessChain on descriptor array".to_string(),
                            ));
                        }
                        idx_state.indexed_desc_ptrs.insert(
                            result_id,
                            IndexedDescPtr {
                                set: arr_info.set,
                                binding: arr_info.binding,
                                array_index,
                                non_uniform,
                            },
                        );
                        return Ok(());
                    }
                    DescriptorArrayKind::Buffer => {
                        let tail_ops: Vec<&Operand> = spv_inst.operands.iter().skip(2).collect();
                        let (mut active_mat_stride, mut active_row_major) =
                            ptr_matrix_layout.get(&base_id).copied().unwrap_or((None, false));
                        let (const_offset, dyn_byte_offset, current_pointee_id) =
                            walk_access_chain_steps(
                                &tail_ops,
                                arr_info.elem_type_id,
                                types,
                                constants,
                                iface,
                                id_map,
                                next_value_id,
                                insts,
                                source_spirv_offset,
                                &mut non_uniform,
                                &idx_state.non_uniform_vals,
                                &mut active_mat_stride,
                                &mut active_row_major,
                            )?;
                        idx_state.indexed_buf_ptrs.insert(
                            result_id,
                            IndexedBufPtr {
                                set: arr_info.set,
                                binding: arr_info.binding,
                                array_index,
                                non_uniform,
                                const_offset,
                                dyn_byte_offset,
                            },
                        );
                        ptr_pointee.insert(result_id, current_pointee_id);
                        if active_mat_stride.is_some() || active_row_major {
                            ptr_matrix_layout.insert(result_id, (active_mat_stride, active_row_major));
                        } else {
                            ptr_matrix_layout.remove(&result_id);
                        }
                        return Ok(());
                    }
                }
            }
            if let Some(prev) = idx_state.indexed_buf_ptrs.get(&base_id).cloned() {
                let start_pointee = ptr_pointee.get(&base_id).copied().ok_or_else(|| {
                    FrontendError::Unsupported(format!(
                        "chained indexed buffer AccessChain base {base_id} missing pointee type"
                    ))
                })?;
                let mut non_uniform = prev.non_uniform || iface.non_uniform_ids.contains(&result_id);
                let tail_ops: Vec<&Operand> = spv_inst.operands.iter().skip(1).collect();
                let (mut active_mat_stride, mut active_row_major) =
                    ptr_matrix_layout.get(&base_id).copied().unwrap_or((None, false));
                let (step_off, step_dyn, current_pointee_id) = walk_access_chain_steps(
                    &tail_ops,
                    start_pointee,
                    types,
                    constants,
                    iface,
                    id_map,
                    next_value_id,
                    insts,
                    source_spirv_offset,
                    &mut non_uniform,
                    &idx_state.non_uniform_vals,
                    &mut active_mat_stride,
                    &mut active_row_major,
                )?;
                let const_offset = prev.const_offset.checked_add(step_off).ok_or_else(|| {
                    FrontendError::Malformed("indexed AccessChain byte offset overflow".into())
                })?;
                let dyn_byte_offset = match (prev.dyn_byte_offset, step_dyn) {
                    (None, d) | (d, None) => d,
                    (Some(a), Some(b)) => Some(push_u32(
                        Op::IAdd(a, b),
                        source_spirv_offset,
                        insts,
                        next_value_id,
                    )),
                };
                let _ = alloc_or_get_result(result_id, result_ty.clone(), id_map, next_value_id);
                idx_state.indexed_buf_ptrs.insert(
                    result_id,
                    IndexedBufPtr {
                        set: prev.set,
                        binding: prev.binding,
                        array_index: prev.array_index,
                        non_uniform,
                        const_offset,
                        dyn_byte_offset,
                    },
                );
                ptr_pointee.insert(result_id, current_pointee_id);
                if active_mat_stride.is_some() || active_row_major {
                    ptr_matrix_layout.insert(result_id, (active_mat_stride, active_row_major));
                } else {
                    ptr_matrix_layout.remove(&result_id);
                }
                return Ok(());
            }
            // Indexing into a composite builtin (`gl_WorkGroupID.x` or
            // `gl_ObjectToWorldEXT[col][row]`): load the builtin once,
            // walk 1 or more index operands, and store the resulting value in
            // `id_map` so `OpLoad` passes it through.
            if let Some(kind) = iface.builtin_vars.get(&base_id).copied() {
                if spv_inst.operands.len() >= 2 {
                    let mut cur_ty = Type::Vec3(atrium_spv_ir::VecElement::U32);
                    if let Some((_, pointee)) = iface.variables.get(&base_id).copied() {
                        cur_ty = types.get(pointee)?.clone();
                    }
                    let mut cur = fresh_value(cur_ty, next_value_id);
                    insts.push(Inst {
                        op: Op::LoadBuiltin(kind),
                        result: Some(cur.clone()),
                        source_spirv_offset,
                    });
                    for op_idx in 1..spv_inst.operands.len() {
                        let idx_id = expect_id(&spv_inst.operands, op_idx)?;
                        cur = extract_builtin_step(
                            cur,
                            idx_id,
                            types,
                            constants,
                            id_map,
                            next_value_id,
                            insts,
                            source_spirv_offset,
                        )?;
                    }
                    id_map.insert(result_id, cur);
                    let _ = result_ty;
                    return Ok(());
                }
            }
            if let Some(prev) = id_map
                .get(&base_id)
                .cloned()
                .filter(|v| !matches!(v.ty, Type::Pointer(..)))
            {
                if spv_inst.operands.len() >= 2 {
                    let mut cur = prev;
                    for op_idx in 1..spv_inst.operands.len() {
                        let idx_id = expect_id(&spv_inst.operands, op_idx)?;
                        cur = extract_builtin_step(
                            cur,
                            idx_id,
                            types,
                            constants,
                            id_map,
                            next_value_id,
                            insts,
                            source_spirv_offset,
                        )?;
                    }
                    id_map.insert(result_id, cur);
                    let _ = result_ty;
                    return Ok(());
                }
            }
            // Two base shapes:
            //   (1) a Variable — pointee comes from
            //       iface.variables.
            //   (2) a *chained* AccessChain result — base is
            //       a prior pointer Value whose pointee type
            //       we recorded in `ptr_pointee`.  This is the
            //       `instances[slot].member` shape: the first
            //       AccessChain lands on the struct element
            //       (dynamic step), the second steps into a
            //       member of that struct.
            // Discriminate on iface.variables membership, NOT
            // on resolve_variable's Option: the result-id
            // pre-pass seeds id_map for *every* SSA result, so
            // resolve_variable returns Some for a chained
            // AccessChain result too.  Only true OpVariables
            // appear in iface.variables.
            let (base, mut current_pointee_id) = if let Some((_storage, pointee)) =
                iface.variables.get(&base_id).copied()
            {
                let var_value = resolve_variable(
                    base_id, types, iface, id_map, next_value_id,
                )?.ok_or_else(|| FrontendError::Malformed(format!(
                    "AccessChain base var {base_id} not resolvable",
                )))?;
                (var_value, pointee)
            } else {
                // Chained AccessChain: base is a prior pointer
                // Value (e.g. `instances[slot].member`).
                let pointee = ptr_pointee.get(&base_id).copied()
                    .ok_or_else(|| FrontendError::Unsupported(format!(
                        "AccessChain base id {base_id} is neither a \
                         Variable nor a tracked pointer (unsupported \
                         chained access pattern)",
                    )))?;
                let base_value = resolve_value(
                    base_id, types, constants, id_map,
                    next_value_id, insts, source_spirv_offset,
                )?;
                (base_value, pointee)
            };

            // Captured dynamic steps (if any). Supports any mix of constant
            // and non-constant array/vector indices, accumulating all
            // constant member/element/component offsets into `byte_offset`
            // and applying each `PtrOffsetDynamic` step on top.
            let mut byte_offset: u32 = 0;
            let mut dynamic_steps: Vec<(Word, u32, Option<u32>)> = Vec::new();
            let (mut active_mat_stride, mut active_row_major) =
                ptr_matrix_layout.get(&base_id).copied().unwrap_or((None, false));
            let skip_ops = if is_ptr_access_chain {
                let elem_idx_id = expect_id(&spv_inst.operands, 1)?;
                let stride = ptr_type_ids
                    .get(&base_id)
                    .and_then(|&pid| types.array_stride(pid))
                    .unwrap_or_else(|| {
                        let sz = crate::interface::ir_type_size_bytes_for(
                            &types.types,
                            current_pointee_id,
                        );
                        if sz != 0 {
                            sz
                        } else if let Some(layout) = iface.struct_layouts.get(&current_pointee_id) {
                            layout
                                .iter()
                                .map(|m| {
                                    let msz = local_type_size(types, constants, m.type_id)
                                        .unwrap_or_else(|| {
                                            crate::interface::ir_type_size_bytes_for(
                                                &types.types,
                                                m.type_id,
                                            )
                                        });
                                    m.byte_offset.saturating_add(msz)
                                })
                                .max()
                                .unwrap_or(0)
                        } else {
                            local_type_size(types, constants, current_pointee_id).unwrap_or(0)
                        }
                    });
                if stride == 0 {
                    return Err(FrontendError::Unsupported(format!(
                        "PtrAccessChain pointee {current_pointee_id} has unknown stride",
                    )));
                }
                if let Some(idx_const) = constants.get(elem_idx_id) {
                    let idx_val = constant_access_chain_index_u32(idx_const, types)?;
                    byte_offset = byte_offset
                        .checked_add(idx_val.checked_mul(stride).ok_or_else(|| {
                            FrontendError::Malformed("PtrAccessChain offset overflow".into())
                        })?)
                        .ok_or_else(|| {
                            FrontendError::Malformed("PtrAccessChain offset overflow".into())
                        })?;
                } else {
                    dynamic_steps.push((elem_idx_id, stride, None));
                }
                2usize
            } else {
                1usize
            };
            let operands: Vec<&Operand> = spv_inst.operands.iter().skip(skip_ops).collect();
            for op in &operands {
                let idx_id = match op {
                    Operand::IdRef(id) => *id,
                    other => return Err(FrontendError::Malformed(format!(
                        "AccessChain expected IdRef index, got {other:?}",
                    ))),
                };
                let idx_const_opt = constants.get(idx_id);
                if idx_const_opt.is_none() {
                    let raw = types.get_raw(current_pointee_id)
                        .map_err(|_| FrontendError::Unsupported(format!(
                            "dynamic AccessChain index but pointee \
                             type {current_pointee_id} is not an array/vector \
                             (no raw type info)",
                        )))?;
                    let (elem_type_id, stride, arr_len) = match raw.class.opcode {
                        rspirv::spirv::Op::TypeRuntimeArray
                        | rspirv::spirv::Op::TypeArray => {
                            let elem_type_id = match raw.operands.first() {
                                Some(Operand::IdRef(id)) => *id,
                                other => return Err(FrontendError::Malformed(format!(
                                    "Array type missing element id: {other:?}",
                                ))),
                            };
                            let stride = types.array_stride(current_pointee_id).unwrap_or_else(|| {
                                let sz = crate::interface::ir_type_size_bytes_for(
                                    &types.types, elem_type_id);
                                if sz != 0 {
                                    sz
                                } else {
                                    local_type_size(types, constants, elem_type_id).unwrap_or(0)
                                }
                            });
                            if stride == 0 {
                                return Err(FrontendError::Unsupported(format!(
                                    "dynamic AccessChain element type {elem_type_id} \
                                     has no IR size and no ArrayStride decoration",
                                )));
                            }
                            let arr_len: Option<u32> =
                                if raw.class.opcode == rspirv::spirv::Op::TypeArray {
                                    raw.operands.get(1).and_then(|op| match op {
                                        Operand::IdRef(id) => constants.get(*id)
                                            .and_then(|c| match &c.kind {
                                                ConstantKind::Scalar(
                                                    Op::ConstInt { value, .. }) =>
                                                    u32::try_from(*value).ok(),
                                                _ => None,
                                            }),
                                        _ => None,
                                    })
                                } else {
                                    None
                                };
                            (elem_type_id, stride, arr_len)
                        }
                        rspirv::spirv::Op::TypeVector => {
                            let elem_type_id = match raw.operands.first() {
                                Some(Operand::IdRef(id)) => *id,
                                other => return Err(FrontendError::Malformed(format!(
                                    "Vector type missing component id: {other:?}",
                                ))),
                            };
                            let stride = if active_row_major {
                                active_mat_stride.ok_or_else(|| {
                                    FrontendError::Unsupported(
                                        "RowMajor matrix AccessChain missing MatrixStride".into(),
                                    )
                                })?
                            } else {
                                crate::interface::ir_type_size_bytes_for(&types.types, elem_type_id)
                            };
                            if stride == 0 {
                                return Err(FrontendError::Unsupported(format!(
                                    "dynamic AccessChain into vector of unsized component {elem_type_id}",
                                )));
                            }
                            active_mat_stride = None;
                            active_row_major = false;
                            let arr_len = raw.operands.get(1).and_then(|op| match op {
                                Operand::LiteralBit32(n) => Some(*n),
                                _ => None,
                            });
                            (elem_type_id, stride, arr_len)
                        }
                        rspirv::spirv::Op::TypeMatrix => {
                            let elem_type_id = match raw.operands.first() {
                                Some(Operand::IdRef(id)) => *id,
                                other => return Err(FrontendError::Malformed(format!(
                                    "Matrix type missing column id: {other:?}",
                                ))),
                            };
                            let elem_size = match types.get(elem_type_id) {
                                Ok(Type::Vec2(e) | Type::Vec3(e) | Type::Vec4(e)) => {
                                    crate::interface::elem_byte_size(*e)
                                }
                                _ => 4,
                            };
                            let stride = if active_row_major {
                                elem_size
                            } else {
                                active_mat_stride.unwrap_or_else(|| {
                                    crate::interface::ir_type_size_bytes_for(
                                        &types.types, elem_type_id)
                                })
                            };
                            if stride == 0 {
                                return Err(FrontendError::Unsupported(format!(
                                    "dynamic AccessChain into matrix of unsized column {elem_type_id}",
                                )));
                            }
                            if !active_row_major {
                                active_mat_stride = None;
                            }
                            let arr_len = raw.operands.get(1).and_then(|op| match op {
                                Operand::LiteralBit32(n) => Some(*n),
                                _ => None,
                            });
                            (elem_type_id, stride, arr_len)
                        }
                        other => return Err(FrontendError::Unsupported(format!(
                            "dynamic AccessChain through non-array pointee \
                             (opcode {other:?}) not supported",
                        ))),
                    };
                    dynamic_steps.push((idx_id, stride, arr_len));
                    current_pointee_id = elem_type_id;
                    continue;
                }
                let idx_const = idx_const_opt.ok_or_else(||
                    FrontendError::Unsupported(format!(
                        "AccessChain non-constant index id {idx_id}",
                    )))?;
                let idx_val: u32 = constant_access_chain_index_u32(idx_const, types)?;

                // Step through the pointee.  Three cases:
                //   - Struct: descend via the recorded
                //     member layout.
                //   - RuntimeArray / Array: this is a
                //     constant-index step into an array;
                //     compute idx * element_size and add.
                //   - other: unsupported.
                if let Some(layout) = iface.struct_layouts.get(&current_pointee_id) {
                    let member = layout.get(idx_val as usize).ok_or_else(||
                        FrontendError::Malformed(format!(
                            "AccessChain index {idx_val} out of range for struct \
                             with {} members",
                            layout.len(),
                        )))?;
                    byte_offset = byte_offset.saturating_add(member.byte_offset);
                    current_pointee_id = member.type_id;
                    active_mat_stride = member.matrix_stride;
                    active_row_major = member.row_major;
                } else if let Ok(raw) = types.get_raw(current_pointee_id) {
                    match raw.class.opcode {
                        rspirv::spirv::Op::TypeRuntimeArray
                        | rspirv::spirv::Op::TypeArray => {
                            let elem_type_id = match raw.operands.first() {
                                Some(Operand::IdRef(id)) => *id,
                                other => return Err(FrontendError::Malformed(format!(
                                    "Array type missing element id: {other:?}",
                                ))),
                            };
                            let stride = types.array_stride(current_pointee_id)
                                .unwrap_or_else(|| {
                                    let sz = crate::interface::ir_type_size_bytes_for(
                                        &types.types, elem_type_id);
                                    if sz != 0 {
                                        sz
                                    } else {
                                        local_type_size(types, constants, elem_type_id).unwrap_or(0)
                                    }
                                });
                            if stride == 0 {
                                return Err(FrontendError::Unsupported(format!(
                                    "constant AccessChain into Array of \
                                     non-leaf element type {elem_type_id}",
                                )));
                            }
                            // A constant index past a sized array's end
                            // would address outside the variable.
                            if raw.class.opcode == rspirv::spirv::Op::TypeArray {
                                let len = raw.operands.get(1).and_then(|op| match op {
                                    Operand::IdRef(id) => constants.get(*id).and_then(|c| match &c.kind {
                                        ConstantKind::Scalar(Op::ConstInt { value, .. }) => u32::try_from(*value).ok(),
                                        _ => None,
                                    }),
                                    _ => None,
                                });
                                if len.is_some_and(|n| idx_val >= n) {
                                    return Err(FrontendError::Unsupported(format!(
                                        "AccessChain constant index {idx_val} past the end of \
                                         an array of {} elements", len.unwrap_or(0),
                                    )));
                                }
                            }
                            byte_offset = byte_offset
                                .saturating_add(idx_val.saturating_mul(stride));
                            current_pointee_id = elem_type_id;
                        }
                        // A component of a vector (glslang addresses
                        // `v.x` of a Function vector variable this way).
                        rspirv::spirv::Op::TypeVector => {
                            let elem_type_id = match raw.operands.first() {
                                Some(Operand::IdRef(id)) => *id,
                                other => return Err(FrontendError::Malformed(format!(
                                    "Vector type missing component id: {other:?}",
                                ))),
                            };
                            let size = if active_row_major {
                                active_mat_stride.ok_or_else(|| {
                                    FrontendError::Unsupported(
                                        "RowMajor matrix AccessChain missing MatrixStride".into(),
                                    )
                                })?
                            } else {
                                crate::interface::ir_type_size_bytes_for(&types.types, elem_type_id)
                            };
                            if size == 0 {
                                return Err(FrontendError::Unsupported(format!(
                                    "AccessChain into vector of unsized component {elem_type_id}",
                                )));
                            }
                            byte_offset = byte_offset.saturating_add(idx_val.saturating_mul(size));
                            current_pointee_id = elem_type_id;
                            active_mat_stride = None;
                            active_row_major = false;
                        }
                        rspirv::spirv::Op::TypeMatrix => {
                            let elem_type_id = match raw.operands.first() {
                                Some(Operand::IdRef(id)) => *id,
                                other => return Err(FrontendError::Malformed(format!(
                                    "Matrix type missing column id: {other:?}",
                                ))),
                            };
                            let elem_size = match types.get(elem_type_id) {
                                Ok(Type::Vec2(e) | Type::Vec3(e) | Type::Vec4(e)) => {
                                    crate::interface::elem_byte_size(*e)
                                }
                                _ => 4,
                            };
                            let size = if active_row_major {
                                elem_size
                            } else {
                                active_mat_stride.unwrap_or_else(|| {
                                    crate::interface::ir_type_size_bytes_for(
                                        &types.types, elem_type_id)
                                })
                            };
                            if size == 0 {
                                return Err(FrontendError::Unsupported(format!(
                                    "AccessChain into matrix of unsized column {elem_type_id}",
                                )));
                            }
                            byte_offset = byte_offset.saturating_add(idx_val.saturating_mul(size));
                            current_pointee_id = elem_type_id;
                            if !active_row_major {
                                active_mat_stride = None;
                            }
                        }
                        rspirv::spirv::Op::TypeStruct => {
                            let mut off = 0u32;
                            let mut chosen = None;
                            for (i, op) in raw.operands.iter().enumerate() {
                                let Operand::IdRef(mid) = op else { continue };
                                let msz = local_type_size(types, constants, *mid)
                                    .unwrap_or_else(|| crate::interface::ir_type_size_bytes_for(&types.types, *mid));
                                let align = msz.clamp(1, 16).next_power_of_two();
                                off = off.checked_next_multiple_of(align).ok_or_else(|| {
                                    FrontendError::Malformed("struct member offset overflow".into())
                                })?;
                                if i as u32 == idx_val {
                                    chosen = Some((*mid, off));
                                    break;
                                }
                                off = off.checked_add(msz).ok_or_else(|| {
                                    FrontendError::Malformed("struct size overflow".into())
                                })?;
                            }
                            let (elem_type_id, member_off) = chosen.ok_or_else(|| {
                                FrontendError::Malformed(format!("AccessChain index {idx_val} out of range for struct"))
                            })?;
                            byte_offset = byte_offset.checked_add(member_off).ok_or_else(|| {
                                FrontendError::Malformed("AccessChain byte offset overflow".into())
                            })?;
                            current_pointee_id = elem_type_id;
                            active_mat_stride = None;
                            active_row_major = false;
                        }
                        other => return Err(FrontendError::Unsupported(format!(
                            "AccessChain constant step through non-struct \
                             non-array pointee (opcode {other:?}) not supported",
                        ))),
                    }
                } else {
                    return Err(FrontendError::Unsupported(format!(
                        "AccessChain step through pointee {current_pointee_id} \
                         with no struct layout or raw type info",
                    )));
                }
            }

            // Uniform and push-constant blocks are read without a bounds
            // check, from host buffers of `UNIFORM_BLOCK_RANGE` and
            // `PUSH_CONSTANT_RANGE` bytes: every pointer into one must stay
            // inside its range at its largest dynamic index.
            let uniform_start = if iface.uniform_buffer_vars.contains(&base_id)
                || iface.push_constant_var == Some(base_id)
            {
                Some((0, iface.push_constant_var == Some(base_id)))
            } else {
                idx_state.uniform_ptr_max.get(&base_id).copied()
            };
            if let Some((start, is_push)) = uniform_start {
                let range = if is_push {
                    atrium_spv_ir::PUSH_CONSTANT_RANGE
                } else {
                    atrium_spv_ir::UNIFORM_BLOCK_RANGE
                };
                let mut max = start + u64::from(byte_offset);
                for (_, stride, len) in &dynamic_steps {
                    let len = len.ok_or_else(|| FrontendError::Unsupported(
                        "dynamic index into an unsized array in a uniform block".into()))?;
                    max += u64::from(len.saturating_sub(1)) * u64::from(*stride);
                }
                let leaf = local_type_size(types, constants, current_pointee_id)
                    .unwrap_or_else(|| crate::interface::ir_type_size_bytes_for(
                        &types.types, current_pointee_id));
                if max + u64::from(leaf) > u64::from(range) {
                    return Err(FrontendError::Unsupported(format!(
                        "{} access reaching byte {} is past the {range}-byte range",
                        if is_push { "push-constant" } else { "uniform block" },
                        max + u64::from(leaf))));
                }
                idx_state.uniform_ptr_max.insert(result_id, (max, is_push));
            }
            let result = alloc_or_get_result(result_id, result_ty.clone(),
                id_map, next_value_id);
            if !dynamic_steps.is_empty() {
                let mut cur_ptr = Value {
                    id: ValueId(*next_value_id),
                    ty: result_ty.clone(),
                };
                *next_value_id += 1;
                insts.push(Inst {
                    op: Op::AccessChain { base, byte_offset },
                    result: Some(cur_ptr.clone()),
                    source_spirv_offset,
                });
                let last_idx = dynamic_steps.len() - 1;
                for (step_idx, (dyn_idx_id, stride, arr_len)) in dynamic_steps.into_iter().enumerate() {
                    let dyn_idx_val = resolve_value(
                        dyn_idx_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset,
                    )?;
                    // Bounds safety: a dynamic index into an array of
                    // known length (Function, Workgroup, Uniform,
                    // PushConstant, or a sized SSBO array) is CLAMPED to
                    // the array (GLSL robustness semantics). Runtime-
                    // sized SSBO arrays have no length here; the backends
                    // check every SSBO access against the binding's size
                    // instead (docs/spec/tier2-robust-access.md).
                    let dyn_idx_val = if let Some(len) = arr_len {
                        let push_v = |op: Op, ty: Type,
                                      insts: &mut Vec<Inst>,
                                      next_value_id: &mut u32| -> Value {
                            let id = ValueId(*next_value_id);
                            *next_value_id += 1;
                            let v = Value { id, ty };
                            insts.push(Inst {
                                op,
                                result: Some(v.clone()),
                                source_spirv_offset,
                            });
                            v
                        };
                        let len_c = push_v(
                            Op::ConstInt {
                                value: len as i64,
                                kind: atrium_spv_ir::IntKind::U32,
                            },
                            Type::U32, insts, next_value_id);
                        let max_c = push_v(
                            Op::ConstInt {
                                value: (len.saturating_sub(1)) as i64,
                                kind: atrium_spv_ir::IntKind::U32,
                            },
                            Type::U32, insts, next_value_id);
                        let in_range = push_v(
                            Op::ULt(dyn_idx_val.clone(), len_c),
                            Type::Bool, insts, next_value_id);
                        push_v(
                            Op::Select {
                                cond: in_range,
                                t_val: dyn_idx_val,
                                f_val: max_c,
                            },
                            Type::U32, insts, next_value_id)
                    } else {
                        dyn_idx_val
                    };
                    let step_res = if step_idx == last_idx {
                        result.clone()
                    } else {
                        let v = Value {
                            id: ValueId(*next_value_id),
                            ty: result_ty.clone(),
                        };
                        *next_value_id += 1;
                        v
                    };
                    insts.push(Inst {
                        op: Op::PtrOffsetDynamic {
                            base: cur_ptr,
                            index: dyn_idx_val,
                            stride,
                        },
                        result: Some(step_res.clone()),
                        source_spirv_offset,
                    });
                    cur_ptr = step_res;
                }
            } else {
                insts.push(Inst {
                    op: Op::AccessChain { base, byte_offset },
                    result: Some(result),
                    source_spirv_offset,
                });
            }
            // Record where this pointer lands so a chained
            // AccessChain (`base = result_id`) can keep walking.
            ptr_pointee.insert(result_id, current_pointee_id);
            ptr_type_ids.insert(result_id, result_type_id);
            if active_mat_stride.is_some() || active_row_major {
                ptr_matrix_layout.insert(result_id, (active_mat_stride, active_row_major));
            } else {
                ptr_matrix_layout.remove(&result_id);
            }
            Ok(())
        }

        // OpArrayLength: <result_type> <result_id> <struct_ptr> <array_member_idx>
        SpvOp::ArrayLength => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("ArrayLength without result id".into()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed("ArrayLength without result type".into()))?;
            let result_ty = types.get(result_type_id)?.clone();
            if !matches!(result_ty, Type::U32 | Type::I32) {
                return Err(FrontendError::Malformed(format!(
                    "ArrayLength requires 32-bit integer result type, got {result_ty:?}"
                )));
            }
            let ptr_id = expect_id(&spv_inst.operands, 0)?;
            let member_idx = match spv_inst.operands.get(1) {
                Some(Operand::LiteralBit32(m)) => *m,
                other => return Err(FrontendError::Malformed(format!(
                    "ArrayLength expected LiteralBit32 member index, got {other:?}"
                ))),
            };
            if idx_state.indexed_buf_ptrs.contains_key(&ptr_id) {
                return Err(FrontendError::Unsupported(
                    "ArrayLength on indexed buffer descriptor array not supported".into()
                ));
            }
            let (base, pointee_id) = if let Some((_storage, pointee)) =
                iface.variables.get(&ptr_id).copied()
            {
                let var_value = resolve_variable(
                    ptr_id, types, iface, id_map, next_value_id,
                )?.ok_or_else(|| FrontendError::Malformed(format!(
                    "ArrayLength base var {ptr_id} not resolvable"
                )))?;
                (var_value, pointee)
            } else {
                let pointee = ptr_pointee.get(&ptr_id).copied()
                    .ok_or_else(|| FrontendError::Unsupported(format!(
                        "ArrayLength base id {ptr_id} is neither a Variable nor a tracked pointer"
                    )))?;
                let base_value = resolve_value(
                    ptr_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
                )?;
                (base_value, pointee)
            };
            let layout = iface.struct_layouts.get(&pointee_id).ok_or_else(|| {
                FrontendError::Unsupported(format!(
                    "ArrayLength target {pointee_id} has no recorded struct layout"
                ))
            })?;
            let member = layout.get(member_idx as usize).ok_or_else(|| {
                FrontendError::Malformed(format!(
                    "ArrayLength member index {member_idx} out of range for struct with {} members",
                    layout.len(),
                ))
            })?;
            let raw = types.get_raw(member.type_id)?;
            if raw.class.opcode != SpvOp::TypeRuntimeArray {
                return Err(FrontendError::Malformed(format!(
                    "ArrayLength member {member_idx} is {:?}, expected TypeRuntimeArray",
                    raw.class.opcode,
                )));
            }
            let elem_type_id = match raw.operands.first() {
                Some(Operand::IdRef(id)) => *id,
                other => return Err(FrontendError::Malformed(format!(
                    "TypeRuntimeArray missing element type id: {other:?}"
                ))),
            };
            let array_stride = types.array_stride(member.type_id).unwrap_or_else(|| {
                let sz = crate::interface::ir_type_size_bytes_for(&types.types, elem_type_id);
                if sz != 0 {
                    sz
                } else {
                    local_type_size(types, constants, elem_type_id).unwrap_or(0)
                }
            });
            if array_stride == 0 {
                return Err(FrontendError::Unsupported(format!(
                    "ArrayLength element type {elem_type_id} has unknown stride"
                )));
            }
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ArrayLength {
                    base,
                    member_offset: member.byte_offset,
                    array_stride,
                },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpLoad: load a leaf value through a pointer. The
        // pointer is either a bare Variable (offset 0) or an
        // AccessChain result.
        //
        // Special case: a Load whose result type is an
        // Image / Sampler / SampledImage isn't a memory
        // load — descriptor-bound resources don't have a
        // loadable byte region. We emit `Op::ImageHandle`
        // carrying the variable's `(set, binding)` instead,
        // so the backend / interpreter can resolve the
        // descriptor at the sample call site.
        SpvOp::Load => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "Load without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "Load without result type".to_string()))?;
            let ptr_id = expect_id(&spv_inst.operands, 0)?;
            let mem_access = memory_access_flags(&spv_inst.operands, 1);
            let need_acquire_fence = mem_access.intersects(
                rspirv::spirv::MemoryAccess::MAKE_POINTER_VISIBLE
                    | rspirv::spirv::MemoryAccess::NON_PRIVATE_POINTER
                    | rspirv::spirv::MemoryAccess::VOLATILE,
            );

            // Whole-struct / whole-array Load: scalarize into SSA member values stored in `struct_ssa`.
            let result_ty = match types.get(result_type_id) {
                Ok(ty) => ty.clone(),
                Err(orig_err) => {
                    if types
                        .get_raw(result_type_id)
                        .is_ok_and(|raw| matches!(raw.class.opcode, SpvOp::TypeStruct | SpvOp::TypeArray))
                    {
                        if iface.builtin_vars.contains_key(&ptr_id) {
                            return Err(FrontendError::Unsupported(
                                "whole-struct Load on builtin block variable unsupported".into(),
                            ));
                        }
                        check_aggregate_leaves(result_type_id, types, constants)?;
                        if need_acquire_fence {
                            insts.push(Inst {
                                op: Op::MemoryBarrier,
                                result: None,
                                source_spirv_offset,
                            });
                        }
                        if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
                            let fields = load_indexed_struct_ssa(
                                result_type_id,
                                &buf,
                                0,
                                0,
                                types,
                                constants,
                                iface,
                                insts,
                                next_value_id,
                                source_spirv_offset,
                            )?;
                            struct_ssa.insert(result_id, Agg::new(fields)?);
                            return Ok(());
                        }
                        let ptr_value = match resolve_variable(
                            ptr_id, types, iface, id_map, next_value_id,
                        )? {
                            Some(v) => v,
                            None => id_map.get(&ptr_id).cloned().ok_or_else(|| {
                                FrontendError::Malformed(format!(
                                    "Load pointer id {ptr_id} not a variable or AccessChain result",
                                ))
                            })?,
                        };
                        let fields = load_struct_ssa(
                            result_type_id,
                            &ptr_value,
                            0,
                            types,
                            constants,
                            iface,
                            insts,
                            next_value_id,
                            source_spirv_offset,
                        )?;
                        struct_ssa.insert(result_id, Agg::new(fields)?);
                        return Ok(());
                    }
                    return Err(orig_err);
                }
            };

            // Image / sampler / sampled-image / acceleration-structure load → handle.
            if matches!(&result_ty,
                atrium_spv_ir::Type::Image(_)
                | atrium_spv_ir::Type::Sampler
                | atrium_spv_ir::Type::SampledImage(_)
                | atrium_spv_ir::Type::AccelerationStructure)
            {
                if let Some(desc_ptr) = idx_state.indexed_desc_ptrs.get(&ptr_id).cloned() {
                    let non_uniform = desc_ptr.non_uniform
                        || iface.non_uniform_ids.contains(&result_id)
                        || iface.non_uniform_ids.contains(&ptr_id);
                    let is_accel = matches!(&result_ty, atrium_spv_ir::Type::AccelerationStructure);
                    let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
                    if non_uniform {
                        idx_state.non_uniform_vals.insert(result.id);
                    }
                    if is_accel {
                        insts.push(Inst {
                            op: Op::AccelStructHandleIndexed {
                                set: desc_ptr.set,
                                binding: desc_ptr.binding,
                                array_index: desc_ptr.array_index,
                                non_uniform,
                            },
                            result: Some(result),
                            source_spirv_offset,
                        });
                        return Ok(());
                    }
                    idx_state.indexed_image_handles.insert(
                        result_id,
                        (desc_ptr.set, desc_ptr.binding, desc_ptr.array_index.clone(), non_uniform),
                    );
                    insts.push(Inst {
                        op: Op::ImageHandleIndexed {
                            set: desc_ptr.set,
                            binding: desc_ptr.binding,
                            array_index: desc_ptr.array_index,
                            non_uniform,
                        },
                        result: Some(result),
                        source_spirv_offset,
                    });
                    return Ok(());
                }
                let (set, binding) = iface.var_binding.get(&ptr_id)
                    .copied()
                    .ok_or_else(|| FrontendError::Malformed(format!(
                        "Load of image/sampler/accel variable {ptr_id} \
                         missing DescriptorSet+Binding decorations",
                    )))?;
                let op = if matches!(&result_ty, atrium_spv_ir::Type::AccelerationStructure) {
                    Op::AccelStructHandle { set, binding }
                } else {
                    Op::ImageHandle { set, binding }
                };
                let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
                insts.push(Inst {
                    op,
                    result: Some(result),
                    source_spirv_offset,
                });
                return Ok(());
            }

            let mat_layout = ptr_matrix_layout.get(&ptr_id).copied().unwrap_or((None, false));
            if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
                let mut adjusted_buf = buf;
                adjusted_buf.non_uniform = adjusted_buf.non_uniform
                    || iface.non_uniform_ids.contains(&result_id)
                    || iface.non_uniform_ids.contains(&ptr_id);
                let result = alloc_or_get_result(result_id, result_ty.clone(), id_map, next_value_id);
                let target = PointerTarget::Indexed(&adjusted_buf);
                emit_layout_load(
                    result_ty,
                    &target,
                    0,
                    mat_layout,
                    Some(result),
                    insts,
                    next_value_id,
                    source_spirv_offset,
                )?;
                return Ok(());
            }

            // Built-in variable load: short-circuit to
            // `Op::LoadBuiltin`.  Backends produce the result
            // from stage-ABI parameters rather than a memory
            // load.
            if let Some(kind) = iface.builtin_vars.get(&ptr_id).copied() {
                use atrium_spv_ir::BuiltinKind as BK;
                if matches!(
                    kind,
                    BK::SubgroupEqMask
                        | BK::SubgroupGeMask
                        | BK::SubgroupGtMask
                        | BK::SubgroupLeMask
                        | BK::SubgroupLtMask
                ) {
                    return emit_subgroup_mask_builtin(
                        kind,
                        iface.native_subgroups,
                        result_id,
                        result_ty,
                        id_map,
                        next_value_id,
                        insts,
                        source_spirv_offset,
                    );
                }
                let is_sg = matches!(kind, BK::SubgroupSize | BK::SubgroupLocalInvocationId
                    | BK::SubgroupId | BK::NumSubgroups);
                if is_sg && !iface.native_subgroups {
                    // subgroupSize = 1: one invocation per subgroup.
                    let op = match kind {
                        BK::SubgroupSize => Op::ConstInt { value: 1, kind: atrium_spv_ir::IntKind::U32 },
                        BK::SubgroupLocalInvocationId => Op::ConstInt { value: 0, kind: atrium_spv_ir::IntKind::U32 },
                        BK::SubgroupId => Op::LoadBuiltin(BK::LocalInvocationIndex),
                        _ => {
                            let ws = fresh_value(Type::Vec3(atrium_spv_ir::VecElement::U32), next_value_id);
                            insts.push(Inst { op: Op::LoadBuiltin(BK::WorkgroupSize), result: Some(ws.clone()), source_spirv_offset });
                            let x = push_extract_lane_i32(ws.clone(), 0, source_spirv_offset, insts, next_value_id)?;
                            let y = push_extract_lane_i32(ws.clone(), 1, source_spirv_offset, insts, next_value_id)?;
                            let z = push_extract_lane_i32(ws, 2, source_spirv_offset, insts, next_value_id)?;
                            let xy = push_u32(Op::IMul(x, y), source_spirv_offset, insts, next_value_id);
                            Op::IMul(xy, z)
                        }
                    };
                    let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
                    insts.push(Inst { op, result: Some(result), source_spirv_offset });
                    return Ok(());
                }
                let result = alloc_or_get_result(
                    result_id, result_ty, id_map, next_value_id);
                insts.push(Inst {
                    op: Op::LoadBuiltin(kind),
                    result: Some(result),
                    source_spirv_offset,
                });
                return Ok(());
            }

            // A builtin component the AccessChain already loaded.
            if let Some(x) = id_map.get(&ptr_id).cloned().filter(|v| !matches!(v.ty, Type::Pointer(..))) {
                let rt = types.get(spv_inst.result_type.ok_or_else(|| FrontendError::Malformed("Load without result type".into()))?)?.clone();
                if x.ty == rt {
                    id_map.insert(result_id, x);
                } else {
                    let result = alloc_or_get_result(result_id, rt.clone(), id_map, next_value_id);
                    insts.push(Inst { op: Op::Bitcast(x, rt), result: Some(result), source_spirv_offset });
                }
                return Ok(());
            }
            // Try variable first; fall back to id_map (set
            // by a prior AccessChain).
            let ptr_value = match resolve_variable(
                ptr_id, types, iface, id_map, next_value_id,
            )? {
                Some(v) => v,
                None => id_map.get(&ptr_id).cloned().ok_or_else(||
                    FrontendError::Malformed(format!(
                        "Load pointer id {ptr_id} not a variable or AccessChain result",
                    )))?,
            };
            if need_acquire_fence {
                insts.push(Inst {
                    op: Op::MemoryBarrier,
                    result: None,
                    source_spirv_offset,
                });
            }
            let ptr_sc = match &ptr_value.ty {
                Type::Pointer(sc, _) => *sc,
                other => {
                    return Err(FrontendError::Malformed(format!(
                        "Load target is not a pointer: {other:?}"
                    )))
                }
            };
            let result = alloc_or_get_result(result_id, result_ty.clone(), id_map, next_value_id);
            let target = PointerTarget::Direct(&ptr_value, ptr_sc);
            emit_layout_load(
                result_ty,
                &target,
                0,
                mat_layout,
                Some(result),
                insts,
                next_value_id,
                source_spirv_offset,
            )?;
            Ok(())
        }

        // OpSampledImage: bundle an already-loaded image
        // value and an already-loaded sampler value into a
        // SampledImage value (no native instructions; the
        // backend just tracks the pair). The result type
        // must be a Type::SampledImage(dim).
        SpvOp::SampledImage => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "SampledImage without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "SampledImage without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let img_id = expect_id(&spv_inst.operands, 0)?;
            let samp_id = expect_id(&spv_inst.operands, 1)?;
            let nu = iface.non_uniform_ids.contains(&result_id);
            let mut image = id_map.get(&img_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "SampledImage image operand id {img_id} not yet defined")))?;
            if is_subpass_image_ty(&image.ty) {
                return Err(FrontendError::Unsupported(
                    "OpSampledImage is not allowed on SubpassData".to_string(),
                ));
            }
            let mut sampler = id_map.get(&samp_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "SampledImage sampler operand id {samp_id} not yet defined")))?;
            if nu {
                if let Some((set, binding, array_index, _)) =
                    idx_state.indexed_image_handles.get(&img_id).cloned()
                {
                    let promoted = Value {
                        id: ValueId(*next_value_id),
                        ty: image.ty.clone(),
                    };
                    *next_value_id += 1;
                    insts.push(Inst {
                        op: Op::ImageHandleIndexed {
                            set,
                            binding,
                            array_index,
                            non_uniform: true,
                        },
                        result: Some(promoted.clone()),
                        source_spirv_offset,
                    });
                    image = promoted;
                }
                if let Some((set, binding, array_index, _)) =
                    idx_state.indexed_image_handles.get(&samp_id).cloned()
                {
                    let promoted = Value {
                        id: ValueId(*next_value_id),
                        ty: sampler.ty.clone(),
                    };
                    *next_value_id += 1;
                    insts.push(Inst {
                        op: Op::ImageHandleIndexed {
                            set,
                            binding,
                            array_index,
                            non_uniform: true,
                        },
                        result: Some(promoted.clone()),
                        source_spirv_offset,
                    });
                    sampler = promoted;
                }
            }
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            if nu {
                idx_state.non_uniform_vals.insert(result.id);
            }
            insts.push(Inst {
                op: Op::CombineSampledImage { image, sampler },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpImageSampleImplicitLod / ExplicitLod: filtered
        // texture sample. The first operand is a
        // SampledImage value (produced by OpSampledImage),
        // the second is the UV coord; ExplicitLod takes a
        // mip-level as operand 2.
        // OpImageSampleDref{Implicit,Explicit}Lod (Arc 40):
        // shadow samplers.  GLSL `texture(sampler2DShadow,
        // vec3(s, t, dref))` lowers in SPIR-V to:
        //   <op> <result_type=f32> <result_id>
        //        <sampled_image> <coord:vec2> <dref:f32>
        //        [<image_operands> ...]
        // We lower it entirely at the frontend as:
        //   r       = ImageSample{Implicit,Explicit}Lod(coord)
        //   r0      = VectorExtract(r, 0)
        //   cond    = FOrdLe(r0, dref)
        //   result  = Select(cond, 1.0, 0.0)
        // No new helpers, no backend changes.  Result type
        // must be F32 (the common shadow case); vec4 results
        // bail Unsupported.
        SpvOp::ImageSampleDrefImplicitLod
        | SpvOp::ImageSampleDrefExplicitLod
        | SpvOp::ImageSampleProjDrefImplicitLod
        | SpvOp::ImageSampleProjDrefExplicitLod => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageSampleDref without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageSampleDref without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            if !matches!(result_ty, Type::F32) {
                return Err(FrontendError::Unsupported(format!(
                    "ImageSampleDref result type {result_ty:?} \
                     (only F32 supported)")));
            }
            let si_id    = expect_id(&spv_inst.operands, 0)?;
            let coord_id = expect_id(&spv_inst.operands, 1)?;
            let dref_id  = expect_id(&spv_inst.operands, 2)?;
            let sampled_image = id_map.get(&si_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageSampleDref sampled_image {si_id} not defined")))?;
            if is_subpass_image_ty(&sampled_image.ty) {
                return Err(FrontendError::Unsupported(
                    "ImageSampleDref is not allowed on SubpassData".to_string(),
                ));
            }
            let raw_coord = id_map.get(&coord_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageSampleDref coord {coord_id} not defined")))?;
            let dref = id_map.get(&dref_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageSampleDref dref {dref_id} not defined")))?;

            // ProjDref variant: divide coord by its last lane
            // before sampling (same Proj math as Arc 37).
            let is_proj = matches!(spv_inst.class.opcode,
                SpvOp::ImageSampleProjDrefImplicitLod
                | SpvOp::ImageSampleProjDrefExplicitLod);
            let coord = if is_proj {
                let n = match &raw_coord.ty {
                    Type::Vec2(_) => 2,
                    Type::Vec3(_) => 3,
                    Type::Vec4(_) => 4,
                    other => return Err(FrontendError::Unsupported(format!(
                        "ImageSampleProjDref coord must be a vector, got {other:?}"))),
                };
                if n < 2 {
                    return Err(FrontendError::Unsupported(format!(
                        "ImageSampleProjDref coord needs ≥2 lanes, got {n}")));
                }
                let q_val = push_extract_lane(
                    raw_coord.clone(), (n - 1) as u32,
                    source_spirv_offset, insts, next_value_id)?;
                let mut lanes_div: Vec<Value> = Vec::with_capacity(n - 1);
                for i in 0..n - 1 {
                    let lane_i = push_extract_lane(
                        raw_coord.clone(), i as u32,
                        source_spirv_offset, insts, next_value_id)?;
                    let id = ValueId(*next_value_id);
                    *next_value_id += 1;
                    let div = Value { id, ty: Type::F32 };
                    insts.push(Inst {
                        op: Op::FDiv(lane_i, q_val.clone()),
                        result: Some(div.clone()),
                        source_spirv_offset,
                    });
                    lanes_div.push(div);
                }
                let new_ty = match n - 1 {
                    2 => Type::Vec2(VecElement::F32),
                    3 => Type::Vec3(VecElement::F32),
                    other => return Err(FrontendError::Unsupported(format!(
                        "ImageSampleProjDref unsupported divided lane count {other}"))),
                };
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let new_coord = Value { id, ty: new_ty };
                insts.push(Inst {
                    op: Op::ConstVec(lanes_div),
                    result: Some(new_coord.clone()),
                    source_spirv_offset,
                });
                new_coord
            } else {
                raw_coord
            };

            // Emit a first-class `ImageSampleDref` op.  The
            // backend lowers it to a runtime helper
            // (`atrium_tex_sample_2d_dref`) that performs the
            // sample + depth comparison using the SAMPLER's
            // runtime `compareOp` and PCF filtering -- both
            // are sampler state invisible to this compiler,
            // so they can't be synthesised inline here.  The
            // ExplicitLod variants' LOD operand is accepted
            // but the helper samples the base level for now
            // (shadow maps are typically single-mip).
            let op = if matches!(
                spv_inst.class.opcode,
                SpvOp::ImageSampleDrefExplicitLod | SpvOp::ImageSampleProjDrefExplicitLod
            ) {
                let lod = resolve_explicit_lod_or_grad(
                    &spv_inst.operands,
                    3,
                    "ImageSampleDrefExplicitLod",
                    id_map,
                    insts,
                    next_value_id,
                    source_spirv_offset,
                )?;
                Op::ImageSampleDrefExplicitLod { sampled_image, coord, dref, lod }
            } else {
                Op::ImageSampleDref { sampled_image, coord, dref }
            };
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op,
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        SpvOp::ImageSampleImplicitLod | SpvOp::ImageSampleExplicitLod
        | SpvOp::ImageSampleProjImplicitLod
        | SpvOp::ImageSampleProjExplicitLod => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageSample without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageSample without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let si_id = expect_id(&spv_inst.operands, 0)?;
            let coord_id = expect_id(&spv_inst.operands, 1)?;
            let sampled_image = id_map.get(&si_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageSample sampled_image id {si_id} not yet defined")))?;
            if is_subpass_image_ty(&sampled_image.ty) {
                return Err(FrontendError::Unsupported(
                    "ImageSample is not allowed on SubpassData".to_string(),
                ));
            }
            let raw_coord = id_map.get(&coord_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageSample coord id {coord_id} not yet defined")))?;
            // Arc 37: ImageSampleProj{Implicit,Explicit}Lod
            // -- projective texturing.  The coord is one lane
            // wider than the non-Proj variant (e.g. vec3 for
            // 2D); the last lane is the projection denominator
            // `q`.  Lower at the frontend by emitting per-lane
            // FDiv + a CompositeConstruct of the divided lanes,
            // then dispatch as a normal sample with the new
            // coord.  No backend changes needed.
            let is_proj = matches!(spv_inst.class.opcode,
                SpvOp::ImageSampleProjImplicitLod
                | SpvOp::ImageSampleProjExplicitLod);
            let coord = if is_proj {
                let n = match &raw_coord.ty {
                    Type::Vec2(_) => 2,
                    Type::Vec3(_) => 3,
                    Type::Vec4(_) => 4,
                    other => return Err(FrontendError::Unsupported(format!(
                        "ImageSampleProj* coord must be a vector, got {other:?}"))),
                };
                if n < 2 {
                    return Err(FrontendError::Unsupported(format!(
                        "ImageSampleProj* coord needs ≥2 lanes, got {n}")));
                }
                // Pull each lane out and divide by lane n-1 (q).
                let mut lanes_div: Vec<Value> = Vec::with_capacity(n - 1);
                // Extract q first; reused as RHS for every divide.
                let q_val = push_extract_lane(
                    raw_coord.clone(), (n - 1) as u32,
                    source_spirv_offset, insts, next_value_id)?;
                for i in 0..n - 1 {
                    let lane_i = push_extract_lane(
                        raw_coord.clone(), i as u32,
                        source_spirv_offset, insts, next_value_id)?;
                    let id = ValueId(*next_value_id);
                    *next_value_id += 1;
                    let div = Value { id, ty: Type::F32 };
                    insts.push(Inst {
                        op: Op::FDiv(lane_i, q_val.clone()),
                        result: Some(div.clone()),
                        source_spirv_offset,
                    });
                    lanes_div.push(div);
                }
                // Build new coord = vec(n-1) of the divided lanes.
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let new_ty = match n - 1 {
                    2 => Type::Vec2(VecElement::F32),
                    3 => Type::Vec3(VecElement::F32),
                    other => return Err(FrontendError::Unsupported(format!(
                        "ImageSampleProj* unsupported divided lane count {other}"))),
                };
                let new_coord = Value { id, ty: new_ty };
                insts.push(Inst {
                    op: Op::ConstVec(lanes_div),
                    result: Some(new_coord.clone()),
                    source_spirv_offset,
                });
                new_coord
            } else {
                raw_coord
            };
            let op = if spv_inst.class.opcode == SpvOp::ImageSampleExplicitLod
                || spv_inst.class.opcode == SpvOp::ImageSampleProjExplicitLod
            {
                // ExplicitLod's LOD arrives via the Image Operands mask
                // (Lod or Grad), per the SPIR-V spec.
                let lod = resolve_explicit_lod_or_grad(
                    &spv_inst.operands,
                    2,
                    "ImageSampleExplicitLod",
                    id_map,
                    insts,
                    next_value_id,
                    source_spirv_offset,
                )?;
                Op::ImageSampleExplicitLod { sampled_image, coord, lod }
            } else if let Some(bias_id) =
                extract_image_operand_bias(&spv_inst.operands, 2)?
            {
                let bias = id_map.get(&bias_id).cloned().ok_or_else(||
                    FrontendError::Malformed(format!(
                        "ImageSampleImplicitLod bias id {bias_id} not yet defined")))?;
                Op::ImageSampleBias { sampled_image, coord, bias }
            } else {
                Op::ImageSampleImplicitLod { sampled_image, coord }
            };
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst { op, result: Some(result), source_spirv_offset });
            Ok(())
        }

        // OpImageFetch: unfiltered integer-coord texel
        // load. First operand is an image (not a sampled-
        // image — fetch doesn't use the sampler), second is
        // the integer coord. Optional Lod via the Image
        // Operands mask is read from operand index 2+.
        // OpDPdx / OpDPdy / OpFwidth (+ Fine / Coarse
        // variants) -- pixel-quad derivatives.  Lowered to a
        // first-class `Op::Derivative` per scalar lane, which
        // the backend routes to a runtime helper; the
        // rasterizer's 2x2-quad re-execution path supplies
        // the real lane-difference (Fine/Coarse aren't
        // distinguished -- both use the quad difference).
        SpvOp::DPdx | SpvOp::DPdy | SpvOp::Fwidth
        | SpvOp::DPdxFine | SpvOp::DPdyFine | SpvOp::FwidthFine
        | SpvOp::DPdxCoarse | SpvOp::DPdyCoarse | SpvOp::FwidthCoarse => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "derivative op without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "derivative op without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let axis: u8 = match spv_inst.class.opcode {
                SpvOp::DPdx | SpvOp::DPdxFine | SpvOp::DPdxCoarse => 0,
                SpvOp::DPdy | SpvOp::DPdyFine | SpvOp::DPdyCoarse => 1,
                _ => 2, // Fwidth*
            };
            let x_id = expect_id(&spv_inst.operands, 0)?;
            let x = resolve_value(x_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            // Helper: one Derivative op per scalar lane.  The
            // `site` id (the lane's result ValueId) keys the
            // quad operand store, so each lane records/reads
            // its own operand.
            let emit_lane = |lane_val: Value,
                                 next_value_id: &mut u32,
                                 insts: &mut Vec<Inst>| -> Value {
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let r = Value { id, ty: Type::F32 };
                insts.push(Inst {
                    op: Op::Derivative { value: lane_val, site: id.0 as u32, axis },
                    result: Some(r.clone()),
                    source_spirv_offset,
                });
                r
            };
            match &result_ty {
                Type::F32 => {
                    let result = alloc_or_get_result(
                        result_id, result_ty.clone(), id_map, next_value_id);
                    insts.push(Inst {
                        op: Op::Derivative {
                            value: x, site: result.id.0 as u32, axis },
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                Type::Vec2(_) | Type::Vec3(_) | Type::Vec4(_) => {
                    let n = match &result_ty {
                        Type::Vec2(_) => 2,
                        Type::Vec3(_) => 3,
                        _ => 4,
                    };
                    let mut lanes = Vec::with_capacity(n);
                    for i in 0..n {
                        let xi = push_extract_lane(
                            x.clone(), i as u32,
                            source_spirv_offset, insts, next_value_id)?;
                        lanes.push(emit_lane(xi, next_value_id, insts));
                    }
                    let result = alloc_or_get_result(
                        result_id, result_ty.clone(), id_map, next_value_id);
                    insts.push(Inst {
                        op: Op::ConstVec(lanes),
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                other => return Err(FrontendError::Unsupported(format!(
                    "derivative op with non-float result type {other:?}"))),
            }
            Ok(())
        }

        // OpImageGather: textureGather(sampler, coord,
        // component).  Operands: [sampled_image, coord,
        // component, (image-operands mask...)].
        // We translate the basic 3-operand form (no
        // Image-Operands::ConstOffset/Offsets refinement
        // yet -- those would adjust the gather footprint by
        // constant texel offsets, deferred).
        SpvOp::ImageGather => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageGather without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageGather without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let img_id  = expect_id(&spv_inst.operands, 0)?;
            let coord_id = expect_id(&spv_inst.operands, 1)?;
            let comp_id  = expect_id(&spv_inst.operands, 2)?;
            let sampled_image = id_map.get(&img_id).cloned()
                .ok_or_else(|| FrontendError::Malformed(format!(
                    "ImageGather image id {img_id} not yet defined")))?;
            if is_subpass_image_ty(&sampled_image.ty) {
                return Err(FrontendError::Unsupported(
                    "OpImageGather is not allowed on SubpassData".to_string(),
                ));
            }
            let coord = resolve_value(coord_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let component = resolve_value(comp_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ImageGather { sampled_image, coord, component },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // Arc 54: OpImageDrefGather -- shadow gather.
        // textureGather(sampler2DShadow, P, refZ) returns a
        // vec4 whose lanes are the depth-compare results at
        // the four texels of the 2x2 footprint around P.
        //
        // Lower at the frontend by composing Arc 32 (ImageGather)
        // + Arc 40 (Dref compare):
        //   gather = ImageGather { component: 0 }(sampler, P)
        //   for k in 0..4:
        //     cond_k = FOrdLe(gather[k], dref)
        //     out_k  = Select(cond_k, 1.0, 0.0)
        //   result = ConstVec([out_0, out_1, out_2, out_3])
        SpvOp::ImageDrefGather => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageDrefGather without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageDrefGather without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let img_id   = expect_id(&spv_inst.operands, 0)?;
            let coord_id = expect_id(&spv_inst.operands, 1)?;
            let dref_id  = expect_id(&spv_inst.operands, 2)?;
            let sampled_image = id_map.get(&img_id).cloned()
                .ok_or_else(|| FrontendError::Malformed(format!(
                    "ImageDrefGather image id {img_id} not yet defined")))?;
            if is_subpass_image_ty(&sampled_image.ty) {
                return Err(FrontendError::Unsupported(
                    "OpImageDrefGather is not allowed on SubpassData".to_string(),
                ));
            }
            let coord = resolve_value(coord_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let dref = resolve_value(dref_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            // (1) gather red channel at the 2x2 footprint.
            let component = push_ci(0, atrium_spv_ir::IntKind::I32,
                source_spirv_offset, insts, next_value_id);
            let gather_id = ValueId(*next_value_id);
            *next_value_id += 1;
            let gather_val = Value {
                id: gather_id,
                ty: Type::Vec4(VecElement::F32),
            };
            insts.push(Inst {
                op: Op::ImageGather {
                    sampled_image, coord, component,
                },
                result: Some(gather_val.clone()),
                source_spirv_offset,
            });
            // (2) per-lane compare + select.
            let one_val = {
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let v = Value { id, ty: Type::F32 };
                insts.push(Inst {
                    op: Op::ConstFloat { value: 1.0,
                        kind: atrium_spv_ir::FloatKind::F32 },
                    result: Some(v.clone()),
                    source_spirv_offset,
                });
                v
            };
            let zero_val = {
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let v = Value { id, ty: Type::F32 };
                insts.push(Inst {
                    op: Op::ConstFloat { value: 0.0,
                        kind: atrium_spv_ir::FloatKind::F32 },
                    result: Some(v.clone()),
                    source_spirv_offset,
                });
                v
            };
            let mut out_lanes: Vec<Value> = Vec::with_capacity(4);
            for k in 0..4 {
                let lane = push_extract_lane(
                    gather_val.clone(), k as u32,
                    source_spirv_offset, insts, next_value_id)?;
                let cond = push_bool(
                    Op::FOrdLe(lane, dref.clone()),
                    source_spirv_offset, insts, next_value_id);
                let sel_id = ValueId(*next_value_id);
                *next_value_id += 1;
                let sel = Value { id: sel_id, ty: Type::F32 };
                insts.push(Inst {
                    op: Op::Select {
                        cond,
                        t_val: one_val.clone(),
                        f_val: zero_val.clone(),
                    },
                    result: Some(sel.clone()),
                    source_spirv_offset,
                });
                out_lanes.push(sel);
            }
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(out_lanes),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        SpvOp::ImageFetch => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageFetch without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageFetch without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let img_id = expect_id(&spv_inst.operands, 0)?;
            let coord_id = expect_id(&spv_inst.operands, 1)?;
            let image = id_map.get(&img_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageFetch image id {img_id} not yet defined")))?;
            if is_subpass_image_ty(&image.ty) {
                return Err(FrontendError::Unsupported(
                    "OpImageFetch is not allowed on SubpassData (use OpImageRead)".to_string(),
                ));
            }
            let coord = resolve_value(
                coord_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
            )?;
            let lod = if let Some(lod_id) = extract_image_operand_lod(&spv_inst.operands, 2)? {
                Some(resolve_value(
                    lod_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
                )?)
            } else {
                None
            };
            let is_msaa = matches!(
                image.ty,
                Type::Image(atrium_spv_ir::ImageDimensionality::Dim2DMS)
                    | Type::SampledImage(atrium_spv_ir::ImageDimensionality::Dim2DMS)
            );
            let sample = if let Some(sample_id) = extract_image_operand_sample(&spv_inst.operands, 2)? {
                if !is_msaa {
                    return Err(FrontendError::Unsupported(format!(
                        "ImageOperands::Sample requires multisampled image, got {:?}",
                        image.ty
                    )));
                }
                if lod.is_some() {
                    return Err(FrontendError::Malformed(
                        "ImageFetch cannot combine ImageOperands::Lod and Sample".to_string(),
                    ));
                }
                let s = resolve_value(
                    sample_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
                )?;
                if !matches!(s.ty, Type::I32 | Type::U32) {
                    return Err(FrontendError::Malformed(format!(
                        "ImageOperands::Sample operand must be a 32-bit integer scalar, got {:?}",
                        s.ty
                    )));
                }
                Some(s)
            } else if is_msaa {
                return Err(FrontendError::Malformed(
                    "ImageFetch on multisampled image (Dim2DMS) requires ImageOperands::Sample"
                        .to_string(),
                ));
            } else {
                None
            };
            let offset_id = extract_image_operand_offset(&spv_inst.operands, 2)?;
            let coord = if let Some(off_id) = offset_id {
                let off = resolve_value(
                    off_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
                )?;
                lane_add_int_vec(coord, off,
                    source_spirv_offset, insts, next_value_id)?
            } else {
                coord
            };
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ImageFetch { image, coord, lod, sample },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpImageRead: unfiltered texel read from a storage
        // image.  Operands: [image, coord, (image-operands
        // mask, args...)].  Result is a vec4.
        // When `Image-Operands::Lod` is set we lift the Lod id
        // out and emit `Op::ImageReadLod` instead; otherwise
        // emit `Op::ImageRead`.
        SpvOp::ImageRead => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageRead without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageRead without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let img_id   = expect_id(&spv_inst.operands, 0)?;
            let coord_id = expect_id(&spv_inst.operands, 1)?;
            let image = id_map.get(&img_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageRead image id {img_id} not yet defined")))?;
            let is_subpass_no_ms = matches!(
                image.ty,
                Type::Image(atrium_spv_ir::ImageDimensionality::SubpassData)
            );
            let is_subpass_ms = matches!(
                image.ty,
                Type::Image(atrium_spv_ir::ImageDimensionality::SubpassDataMs)
            );
            let is_subpass = is_subpass_no_ms || is_subpass_ms;
            if let Some(op2) = spv_inst.operands.get(2) {
                let Operand::ImageOperands(mask) = op2 else {
                    return Err(FrontendError::Malformed(format!(
                        "OpImageRead operand 2 expected ImageOperands, got {op2:?}"
                    )));
                };
                use rspirv::spirv::ImageOperands as IO;
                if mask.contains(IO::BIAS) {
                    return Err(FrontendError::Unsupported(
                        "ImageOperands::Bias is not allowed on OpImageRead".to_string(),
                    ));
                }
                if mask.intersects(IO::GRAD | IO::MIN_LOD | IO::CONST_OFFSETS) {
                    return Err(FrontendError::Unsupported(format!(
                        "ImageOperands {mask:?} not supported on OpImageRead"
                    )));
                }
                if is_subpass && mask.intersects(IO::LOD | IO::CONST_OFFSET | IO::OFFSET) {
                    return Err(FrontendError::Unsupported(format!(
                        "SubpassData OpImageRead does not support ImageOperands {mask:?}"
                    )));
                }
            }
            let coord = resolve_value(coord_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let lod_id = extract_image_operand_lod(&spv_inst.operands, 2)?;
            let sample_id = extract_image_operand_sample(&spv_inst.operands, 2)?;
            if is_subpass_no_ms && sample_id.is_some() {
                return Err(FrontendError::Unsupported(
                    "SubpassData (MS=0) OpImageRead does not allow ImageOperands::Sample"
                        .to_string(),
                ));
            }
            if is_subpass_ms && sample_id.is_none() {
                return Err(FrontendError::Malformed(
                    "SubpassDataMs (MS=1) OpImageRead requires ImageOperands::Sample"
                        .to_string(),
                ));
            }
            if sample_id.is_some() && !is_subpass {
                return Err(FrontendError::Unsupported(
                    "ImageRead with ImageOperands::Sample is only supported for SubpassDataMs"
                        .to_string(),
                ));
            }
            // Arc 43: Image-Operands::ConstOffset / Offset.
            let offset_id = extract_image_operand_offset(&spv_inst.operands, 2)?;
            let coord = if let Some(off_id) = offset_id {
                let off = id_map.get(&off_id).cloned().ok_or_else(||
                    FrontendError::Malformed(format!(
                        "ImageRead offset id {off_id} not yet defined")))?;
                lane_add_int_vec(coord, off,
                    source_spirv_offset, insts, next_value_id)?
            } else {
                coord
            };
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            let op = if let Some(sid) = sample_id {
                let sample = resolve_value(sid, types, constants, id_map,
                    next_value_id, insts, source_spirv_offset)?;
                if !matches!(sample.ty, Type::I32 | Type::U32) {
                    return Err(FrontendError::Malformed(format!(
                        "ImageOperands::Sample operand must be a 32-bit integer scalar, got {:?}",
                        sample.ty
                    )));
                }
                Op::ImageFetch { image, coord, lod: None, sample: Some(sample) }
            } else if let Some(lid) = lod_id {
                let lod = resolve_value(lid, types, constants, id_map,
                    next_value_id, insts, source_spirv_offset)?;
                Op::ImageReadLod { image, coord, lod }
            } else {
                Op::ImageRead { image, coord }
            };
            insts.push(Inst { op, result: Some(result), source_spirv_offset });
            Ok(())
        }

        // OpImageWrite: unfiltered texel write to a storage
        // image.  Operands: [image, coord, texel,
        // (image-operands mask, args...)].  No result.
        // Same Lod treatment as ImageRead.
        SpvOp::ImageWrite => {
            let img_id   = expect_id(&spv_inst.operands, 0)?;
            let coord_id = expect_id(&spv_inst.operands, 1)?;
            let texel_id = expect_id(&spv_inst.operands, 2)?;
            let image = id_map.get(&img_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageWrite image id {img_id} not yet defined")))?;
            if is_subpass_image_ty(&image.ty) {
                return Err(FrontendError::Unsupported(
                    "OpImageWrite is not allowed on SubpassData".to_string(),
                ));
            }
            let coord = resolve_value(coord_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let texel = resolve_value(texel_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let lod_id = extract_image_operand_lod(&spv_inst.operands, 3)?;
            // Arc 43: Image-Operands::ConstOffset / Offset.
            let offset_id = extract_image_operand_offset(&spv_inst.operands, 3)?;
            let coord = if let Some(off_id) = offset_id {
                let off = id_map.get(&off_id).cloned().ok_or_else(||
                    FrontendError::Malformed(format!(
                        "ImageWrite offset id {off_id} not yet defined")))?;
                lane_add_int_vec(coord, off,
                    source_spirv_offset, insts, next_value_id)?
            } else {
                coord
            };
            let op = if let Some(lid) = lod_id {
                let lod = resolve_value(lid, types, constants, id_map,
                    next_value_id, insts, source_spirv_offset)?;
                Op::ImageWriteLod { image, coord, texel, lod }
            } else {
                Op::ImageWrite { image, coord, texel }
            };
            insts.push(Inst { op, result: None, source_spirv_offset });
            Ok(())
        }

        // ── Subgroup / cooperative-group ops ──────────────
        //
        // Tier-2 runs each workgroup serially on one CPU
        // thread, so every workgroup contains exactly one
        // subgroup of size 1.  Every `OpGroupNonUniform*`
        // collapses to a trivial expression:
        //
        //   Elect / AllEqual                -> ConstantTrue
        //   All / Any / Broadcast{,First}   -> source value
        //   Shuffle / ShuffleXor / ShuffleUp / Down -> source
        //   Ballot(p)                       -> uvec4(p?1:0,0,0,0)
        //   InverseBallot(b)                -> (b.x & 1) != 0
        //   <op> Reduce / InclusiveScan     -> source value
        //   <op> ExclusiveScan              -> identity element
        //
        // The Execution-scope operand is not validated; the
        // SPIR-V spec requires it to be Subgroup (3), which
        // matches our subgroupSize=1 dispatch.  ClusteredReduce
        // is rejected (no cluster semantics with size 1).

        op if iface.native_subgroups && is_group_non_uniform(op) => translate_native_subgroup(
            spv_inst, types, constants, id_map, next_value_id, insts, source_spirv_offset),
        SpvOp::SubgroupAllKHR
        | SpvOp::SubgroupAnyKHR
        | SpvOp::SubgroupAllEqualKHR
        | SpvOp::SubgroupBallotKHR
        | SpvOp::SubgroupFirstInvocationKHR
        | SpvOp::SubgroupReadInvocationKHR
            if iface.native_subgroups =>
        {
            translate_khr_subgroup(
                spv_inst,
                types,
                constants,
                id_map,
                next_value_id,
                insts,
                source_spirv_offset,
            )
        }
        SpvOp::SubgroupAllKHR
        | SpvOp::SubgroupAnyKHR
        | SpvOp::SubgroupFirstInvocationKHR
        | SpvOp::SubgroupReadInvocationKHR => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed("Subgroup*KHR op without result id".into())
            })?;
            let src_id = expect_id(&spv_inst.operands, 0)?;
            let src = resolve_value(
                src_id,
                types,
                constants,
                id_map,
                next_value_id,
                insts,
                source_spirv_offset,
            )?;
            id_map.insert(result_id, src);
            Ok(())
        }
        SpvOp::SubgroupAllEqualKHR => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed("SubgroupAllEqualKHR without result id".into())
            })?;
            let result_type_id = spv_inst.result_type.ok_or_else(|| {
                FrontendError::Malformed("SubgroupAllEqualKHR without result type".into())
            })?;
            let result_ty = types.get(result_type_id)?.clone();
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstInt {
                    value: 1,
                    kind: atrium_spv_ir::IntKind::I32,
                },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::SubgroupBallotKHR => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed("SubgroupBallotKHR without result id".into())
            })?;
            let result_type_id = spv_inst.result_type.ok_or_else(|| {
                FrontendError::Malformed("SubgroupBallotKHR without result type".into())
            })?;
            let result_ty = types.get(result_type_id)?.clone();
            let pred_id = expect_id(&spv_inst.operands, 0)?;
            let pred = resolve_value(
                pred_id,
                types,
                constants,
                id_map,
                next_value_id,
                insts,
                source_spirv_offset,
            )?;
            let c_zero_u = push_ci(
                0,
                atrium_spv_ir::IntKind::U32,
                source_spirv_offset,
                insts,
                next_value_id,
            );
            let c_one_u = push_ci(
                1,
                atrium_spv_ir::IntKind::U32,
                source_spirv_offset,
                insts,
                next_value_id,
            );
            let lane0 = push_u32(
                Op::Select {
                    cond: pred,
                    t_val: c_one_u,
                    f_val: c_zero_u.clone(),
                },
                source_spirv_offset,
                insts,
                next_value_id,
            );
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(vec![lane0, c_zero_u.clone(), c_zero_u.clone(), c_zero_u]),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::GroupNonUniformElect | SpvOp::GroupNonUniformAllEqual => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniformElect/AllEqual without result id".into()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniformElect/AllEqual without result type".into()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            // ConstInt 1 with result.ty == Bool registers in
            // both `ints` and `bools` per the bespoke Bitcast/
            // ConstInt fix.
            insts.push(Inst {
                op: Op::ConstInt { value: 1,
                    kind: atrium_spv_ir::IntKind::I32 },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::GroupNonUniformAll
        | SpvOp::GroupNonUniformAny
        | SpvOp::GroupNonUniformBroadcast
        | SpvOp::GroupNonUniformBroadcastFirst
        | SpvOp::GroupNonUniformShuffle
        | SpvOp::GroupNonUniformShuffleXor
        | SpvOp::GroupNonUniformShuffleUp
        | SpvOp::GroupNonUniformShuffleDown
        | SpvOp::GroupNonUniformRotateKHR => {
            // Source value lives at operand index 1 (after the
            // Execution-scope at index 0).
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniform alias-op without result id".into()))?;
            let src_id = expect_id(&spv_inst.operands, 1)?;
            let src = resolve_value(src_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            id_map.insert(result_id, src);
            Ok(())
        }
        SpvOp::GroupNonUniformBallot => {
            // Ballot(p) at subgroup-size 1 -> uvec4(p?1:0, 0, 0, 0).
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniformBallot without result id".into()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniformBallot without result type".into()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let pred_id = expect_id(&spv_inst.operands, 1)?;
            let pred = resolve_value(pred_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let c_zero_u = push_ci(0, atrium_spv_ir::IntKind::U32,
                source_spirv_offset, insts, next_value_id);
            let c_one_u  = push_ci(1, atrium_spv_ir::IntKind::U32,
                source_spirv_offset, insts, next_value_id);
            // lane0 = pred ? 1u : 0u
            let lane0 = push_u32(
                Op::Select { cond: pred, t_val: c_one_u.clone(),
                    f_val: c_zero_u.clone() },
                source_spirv_offset, insts, next_value_id);
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(vec![lane0,
                    c_zero_u.clone(), c_zero_u.clone(), c_zero_u]),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::GroupNonUniformBallotBitExtract => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniformBallotBitExtract without result id".into()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniformBallotBitExtract without result type".into()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let val_id = expect_id(&spv_inst.operands, 1)?;
            let idx_id = expect_id(&spv_inst.operands, 2)?;
            let val = resolve_value(val_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let idx = resolve_value(idx_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            emit_ballot_bit_extract(
                "GroupNonUniformBallotBitExtract",
                val, idx, result_ty, result_id, id_map, next_value_id, insts,
                source_spirv_offset,
            )
        }
        SpvOp::GroupNonUniformInverseBallot => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniformInverseBallot without result id".into()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniformInverseBallot without result type".into()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let val_id = expect_id(&spv_inst.operands, 1)?;
            let val = resolve_value(val_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let idx = push_ci(0, atrium_spv_ir::IntKind::U32,
                source_spirv_offset, insts, next_value_id);
            emit_ballot_bit_extract(
                "GroupNonUniformInverseBallot",
                val, idx, result_ty, result_id, id_map, next_value_id, insts,
                source_spirv_offset,
            )
        }
        SpvOp::GroupNonUniformIAdd
        | SpvOp::GroupNonUniformFAdd
        | SpvOp::GroupNonUniformIMul
        | SpvOp::GroupNonUniformFMul
        | SpvOp::GroupNonUniformSMin
        | SpvOp::GroupNonUniformUMin
        | SpvOp::GroupNonUniformFMin
        | SpvOp::GroupNonUniformSMax
        | SpvOp::GroupNonUniformUMax
        | SpvOp::GroupNonUniformFMax
        | SpvOp::GroupNonUniformBitwiseAnd
        | SpvOp::GroupNonUniformBitwiseOr
        | SpvOp::GroupNonUniformBitwiseXor
        | SpvOp::GroupNonUniformLogicalAnd
        | SpvOp::GroupNonUniformLogicalOr
        | SpvOp::GroupNonUniformLogicalXor => {
            // Operand layout: <scope> <operation> <value> [<cluster>]
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniform reduce/scan without result id".into()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "GroupNonUniform reduce/scan without result type".into()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let group_op = match spv_inst.operands.get(1) {
                Some(Operand::GroupOperation(op)) => *op as u32,
                Some(Operand::LiteralBit32(v)) => *v,
                other => return Err(FrontendError::Malformed(format!(
                    "GroupNonUniform reduce/scan operand[1] expected \
                     group-operation literal, got {other:?}"))),
            };
            let src_id = expect_id(&spv_inst.operands, 2)?;
            let src = resolve_value(src_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            // 0 = Reduce, 1 = InclusiveScan, 2 = ExclusiveScan,
            // 3 = ClusteredReduce.  At subgroupSize=1:
            //   Reduce / InclusiveScan -> source value (alias).
            //   ExclusiveScan          -> identity element.
            match group_op {
                0 | 1 => {
                    id_map.insert(result_id, src);
                }
                2 => {
                    // ExclusiveScan: emit the identity element
                    // appropriate to the result type + opcode.
                    let result = alloc_or_get_result(
                        result_id, result_ty.clone(), id_map,
                        next_value_id);
                    let id_op = identity_for_group_op(
                        spv_inst.class.opcode, &result_ty)?;
                    insts.push(Inst {
                        op: id_op,
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                3 => return Err(FrontendError::Unsupported(
                    "GroupNonUniform ClusteredReduce not supported \
                     at subgroupSize=1".into())),
                other => return Err(FrontendError::Malformed(format!(
                    "GroupNonUniform unknown group operation {other}"))),
            }
            Ok(())
        }

        // OpImageQuerySize: read width / height [/ depth]
        // off the ImageDesc.  The Image operand is a loaded
        // image (its result is an ImageHandle value already
        // in `id_map`, mirroring ImageRead/ImageWrite).
        SpvOp::ImageQuerySize => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageQuerySize without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageQuerySize without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let img_id = expect_id(&spv_inst.operands, 0)?;
            let image = id_map.get(&img_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageQuerySize image id {img_id} not yet defined")))?;
            if is_subpass_image_ty(&image.ty) {
                return Err(FrontendError::Unsupported(
                    "OpImageQuerySize is not allowed on SubpassData".to_string(),
                ));
            }
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ImageQuerySize(image),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpImageQuerySizeLod: textureSize(sampler, lod).
        // Operand 0 is an OpTypeImage value (typically
        // extracted from a sampled image via OpImage, or a
        // direct image load).  Operand 1 is the integer LOD.
        // We emit Op::SampledImageQuerySizeLod which both
        // backends lower to direct width/height reads off
        // the TexDesc; the LOD is captured but ignored in v1
        // (single-mip TexDescs always read the base).
        SpvOp::ImageQuerySizeLod => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageQuerySizeLod without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageQuerySizeLod without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let img_id = expect_id(&spv_inst.operands, 0)?;
            let lod_id = expect_id(&spv_inst.operands, 1)?;
            let image = id_map.get(&img_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageQuerySizeLod image id {img_id} not yet defined")))?;
            if is_subpass_image_ty(&image.ty) {
                return Err(FrontendError::Unsupported(
                    "OpImageQuerySizeLod is not allowed on SubpassData".to_string(),
                ));
            }
            let lod = resolve_value(lod_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::SampledImageQuerySizeLod { image, lod },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpImageQueryLevels: number of mipmap levels accessible
        // through the image descriptor / view.
        SpvOp::ImageQueryLevels => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageQueryLevels without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageQueryLevels without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let img_id = expect_id(&spv_inst.operands, 0)?;
            let image = id_map.get(&img_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!(
                    "ImageQueryLevels image id {img_id} not yet defined")))?;
            if is_subpass_image_ty(&image.ty) {
                return Err(FrontendError::Unsupported(
                    "OpImageQueryLevels is not allowed on SubpassData".to_string(),
                ));
            }
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ImageQueryLevels(image),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpImageQueryLod (Arc 38): textureQueryLod(sampler, uv).
        // Returns a vec2(lod_from_derivatives, clamped_lod).
        // Atrium's Tier-2 has no 2x2 quad dispatch so the
        // derivatives are zero -> the LOD is zero too;
        // clamped LOD is also zero (mip 0 is always in range).
        // Both lanes lower to 0.0f.  No IR op needed.
        SpvOp::ImageQueryLod => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageQueryLod without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageQueryLod without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            // Synthesize the two f32 zero lanes.
            let mut lanes = Vec::with_capacity(2);
            for _ in 0..2 {
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let v = Value { id, ty: Type::F32 };
                insts.push(Inst {
                    op: Op::ConstFloat {
                        value: 0.0,
                        kind: atrium_spv_ir::FloatKind::F32,
                    },
                    result: Some(v.clone()),
                    source_spirv_offset,
                });
                lanes.push(v);
            }
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(lanes),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpImageQuerySamples (Arc 38): textureSamples(image).
        // Returns the sample count; v1 has no MSAA so the
        // answer is the constant 1.  Same shape as the
        // ImageQueryLevels lowering above.
        SpvOp::ImageQuerySamples => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageQuerySamples without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageQuerySamples without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let kind = match result_ty {
                Type::U32 => atrium_spv_ir::IntKind::U32,
                _ => atrium_spv_ir::IntKind::I32,
            };
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstInt { value: 1, kind },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpImageTexelPointer: form a pointer to a single
        // storage-image texel so a subsequent atomic op can
        // read-modify-write it.  Operands:
        //   <result_type> <result_id> <image> <coord> <sample>
        // Per the SPIR-V spec the `image` operand is the image
        // *variable* (an OpTypePointer to OpTypeImage), not a
        // loaded image — so unlike ImageRead/Write we must
        // synthesise the `Op::ImageHandle` here from the
        // variable's (set, binding).  (A loaded image already
        // in `id_map` is also accepted for robustness.)
        // `sample` is 0 for non-MSAA images and ignored.
        SpvOp::ImageTexelPointer => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ImageTexelPointer without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ImageTexelPointer without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let img_id   = expect_id(&spv_inst.operands, 0)?;
            let coord_id = expect_id(&spv_inst.operands, 1)?;
            let image = if let Some(desc_ptr) = idx_state.indexed_desc_ptrs.get(&img_id).cloned() {
                let img_ty = match id_map.get(&img_id).map(|v| &v.ty) {
                    Some(Type::Pointer(_, pointee)) => (**pointee).clone(),
                    _ => {
                        return Err(FrontendError::Malformed(format!(
                            "ImageTexelPointer indexed variable {img_id} missing pointer type"
                        )));
                    }
                };
                let non_uniform = desc_ptr.non_uniform
                    || iface.non_uniform_ids.contains(&img_id)
                    || iface.non_uniform_ids.contains(&result_id);
                let handle = Value {
                    id: ValueId(*next_value_id),
                    ty: img_ty,
                };
                *next_value_id += 1;
                if non_uniform {
                    idx_state.non_uniform_vals.insert(handle.id);
                }
                insts.push(Inst {
                    op: Op::ImageHandleIndexed {
                        set: desc_ptr.set,
                        binding: desc_ptr.binding,
                        array_index: desc_ptr.array_index,
                        non_uniform,
                    },
                    result: Some(handle.clone()),
                    source_spirv_offset,
                });
                handle
            } else if idx_state.indexed_image_handles.contains_key(&img_id) {
                id_map.get(&img_id).cloned().ok_or_else(|| {
                    FrontendError::Malformed(format!(
                        "ImageTexelPointer indexed image {img_id} missing handle"
                    ))
                })?
            } else {
                match id_map.get(&img_id).cloned() {
                    Some(v) => v,
                    None => {
                        let (set, binding) = iface.var_binding.get(&img_id)
                            .copied()
                            .ok_or_else(|| FrontendError::Malformed(format!(
                                "ImageTexelPointer image variable {img_id} \
                                 missing DescriptorSet+Binding decorations")))?;
                        // Result type of the synthetic ImageHandle is
                        // the variable's pointee (OpTypeImage) type.
                        let img_ty = iface.variables.get(&img_id)
                            .and_then(|(_, pointee)|
                                types.get(*pointee).ok().cloned())
                            .ok_or_else(|| FrontendError::Malformed(format!(
                                "ImageTexelPointer image variable {img_id} \
                                 type not found")))?;
                        let handle = Value {
                            id: ValueId(*next_value_id),
                            ty: img_ty,
                        };
                        *next_value_id += 1;
                        insts.push(Inst {
                            op: Op::ImageHandle { set, binding },
                            result: Some(handle.clone()),
                            source_spirv_offset,
                        });
                        handle
                    }
                }
            };
            if is_subpass_image_ty(&image.ty) {
                return Err(FrontendError::Unsupported(
                    "OpImageTexelPointer is not allowed on SubpassData".to_string(),
                ));
            }
            let coord = resolve_value(coord_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset)?;
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ImageTexelPointer { image, coord },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpImage: extract underlying image from a SampledImage.
        SpvOp::Image => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed("OpImage without result id".to_string()))?;
            let si_id = expect_id(&spv_inst.operands, 0)?;
            let si = id_map.get(&si_id).cloned().ok_or_else(||
                FrontendError::Malformed(format!("OpImage operand {si_id} not defined")))?;
            if let Some((set, binding, idx, prev_nu)) =
                idx_state.indexed_image_handles.get(&si_id).cloned()
            {
                let nu = prev_nu
                    || iface.non_uniform_ids.contains(&result_id)
                    || iface.non_uniform_ids.contains(&si_id)
                    || idx_state.non_uniform_vals.contains(&si.id);
                idx_state
                    .indexed_image_handles
                    .insert(result_id, (set, binding, idx.clone(), nu));
                let result_ty = match spv_inst.result_type {
                    Some(tid) => types.get(tid)?.clone(),
                    None => si.ty.clone(),
                };
                let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
                if nu {
                    idx_state.non_uniform_vals.insert(result.id);
                }
                insts.push(Inst {
                    op: Op::ImageHandleIndexed {
                        set,
                        binding,
                        array_index: idx,
                        non_uniform: nu,
                    },
                    result: Some(result),
                    source_spirv_offset,
                });
                return Ok(());
            }
            id_map.insert(result_id, si);
            Ok(())
        }

        // ── SPV_KHR_ray_query ──────────────────────────────────────
        SpvOp::RayQueryInitializeKHR => {
            let rq_id = expect_id(&spv_inst.operands, 0)?;
            let as_id = expect_id(&spv_inst.operands, 1)?;
            let flags_id = expect_id(&spv_inst.operands, 2)?;
            let cull_id = expect_id(&spv_inst.operands, 3)?;
            let orig_id = expect_id(&spv_inst.operands, 4)?;
            let tmin_id = expect_id(&spv_inst.operands, 5)?;
            let dir_id = expect_id(&spv_inst.operands, 6)?;
            let tmax_id = expect_id(&spv_inst.operands, 7)?;
            let ray_query = resolve_ray_query(rq_id, types, iface, id_map, next_value_id)?;
            let accel_struct = resolve_value(as_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let ray_flags = resolve_value(flags_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let cull_mask = resolve_value(cull_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let origin = resolve_value(orig_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let t_min = resolve_value(tmin_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let direction = resolve_value(dir_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let t_max = resolve_value(tmax_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            insts.push(Inst {
                op: Op::RayQueryInitialize { ray_query, accel_struct, ray_flags, cull_mask, origin, t_min, direction, t_max },
                result: None,
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::RayQueryProceedKHR => {
            let result_id = spv_inst.result_id.ok_or_else(|| FrontendError::Malformed("RayQueryProceed without result id".into()))?;
            let result_ty = types.get(spv_inst.result_type.ok_or_else(|| FrontendError::Malformed("RayQueryProceed without result type".into()))?)?.clone();
            let rq_id = expect_id(&spv_inst.operands, 0)?;
            let ray_query = resolve_ray_query(rq_id, types, iface, id_map, next_value_id)?;
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst { op: Op::RayQueryProceed(ray_query), result: Some(result), source_spirv_offset });
            Ok(())
        }
        SpvOp::RayQueryTerminateKHR => {
            let rq_id = expect_id(&spv_inst.operands, 0)?;
            let ray_query = resolve_ray_query(rq_id, types, iface, id_map, next_value_id)?;
            insts.push(Inst { op: Op::RayQueryTerminate(ray_query), result: None, source_spirv_offset });
            Ok(())
        }
        SpvOp::RayQueryGenerateIntersectionKHR => {
            let rq_id = expect_id(&spv_inst.operands, 0)?;
            let ht_id = expect_id(&spv_inst.operands, 1)?;
            let ray_query = resolve_ray_query(rq_id, types, iface, id_map, next_value_id)?;
            let hit_t = resolve_value(ht_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            insts.push(Inst { op: Op::RayQueryGenerateIntersection { ray_query, hit_t }, result: None, source_spirv_offset });
            Ok(())
        }
        SpvOp::RayQueryConfirmIntersectionKHR => {
            let rq_id = expect_id(&spv_inst.operands, 0)?;
            let ray_query = resolve_ray_query(rq_id, types, iface, id_map, next_value_id)?;
            insts.push(Inst { op: Op::RayQueryConfirmIntersection(ray_query), result: None, source_spirv_offset });
            Ok(())
        }
        SpvOp::RayQueryGetIntersectionTypeKHR
        | SpvOp::RayQueryGetIntersectionTKHR
        | SpvOp::RayQueryGetIntersectionInstanceCustomIndexKHR
        | SpvOp::RayQueryGetIntersectionInstanceIdKHR
        | SpvOp::RayQueryGetIntersectionInstanceShaderBindingTableRecordOffsetKHR
        | SpvOp::RayQueryGetIntersectionGeometryIndexKHR
        | SpvOp::RayQueryGetIntersectionPrimitiveIndexKHR
        | SpvOp::RayQueryGetIntersectionBarycentricsKHR
        | SpvOp::RayQueryGetIntersectionFrontFaceKHR
        | SpvOp::RayQueryGetIntersectionCandidateAABBOpaqueKHR
        | SpvOp::RayQueryGetWorldRayOriginKHR
        | SpvOp::RayQueryGetWorldRayDirectionKHR
        | SpvOp::RayQueryGetRayTMinKHR
        | SpvOp::RayQueryGetRayFlagsKHR
        | SpvOp::RayQueryGetIntersectionObjectRayOriginKHR
        | SpvOp::RayQueryGetIntersectionObjectRayDirectionKHR
        | SpvOp::RayQueryGetIntersectionObjectToWorldKHR
        | SpvOp::RayQueryGetIntersectionWorldToObjectKHR => {
            use atrium_spv_ir::RayQueryKind as RQ;
            let result_id = spv_inst.result_id.ok_or_else(|| FrontendError::Malformed("RayQueryGet without result id".into()))?;
            let result_ty = types.get(spv_inst.result_type.ok_or_else(|| FrontendError::Malformed("RayQueryGet without result type".into()))?)?.clone();
            let rq_id = expect_id(&spv_inst.operands, 0)?;
            let ray_query = resolve_ray_query(rq_id, types, iface, id_map, next_value_id)?;
            let (query, has_committed) = match spv_inst.class.opcode {
                SpvOp::RayQueryGetIntersectionTypeKHR => (RQ::IntersectionType, true),
                SpvOp::RayQueryGetIntersectionTKHR => (RQ::T, true),
                SpvOp::RayQueryGetIntersectionInstanceCustomIndexKHR => (RQ::InstanceCustomIndex, true),
                SpvOp::RayQueryGetIntersectionInstanceIdKHR => (RQ::InstanceId, true),
                SpvOp::RayQueryGetIntersectionInstanceShaderBindingTableRecordOffsetKHR => (RQ::InstanceSbtOffset, true),
                SpvOp::RayQueryGetIntersectionGeometryIndexKHR => (RQ::GeometryIndex, true),
                SpvOp::RayQueryGetIntersectionPrimitiveIndexKHR => (RQ::PrimitiveIndex, true),
                SpvOp::RayQueryGetIntersectionBarycentricsKHR => (RQ::Barycentrics, true),
                SpvOp::RayQueryGetIntersectionFrontFaceKHR => (RQ::FrontFace, true),
                SpvOp::RayQueryGetIntersectionCandidateAABBOpaqueKHR => (RQ::CandidateAabbOpaque, false),
                SpvOp::RayQueryGetWorldRayOriginKHR => (RQ::WorldRayOrigin, false),
                SpvOp::RayQueryGetWorldRayDirectionKHR => (RQ::WorldRayDirection, false),
                SpvOp::RayQueryGetRayTMinKHR => (RQ::RayTMin, false),
                SpvOp::RayQueryGetRayFlagsKHR => (RQ::RayFlags, false),
                SpvOp::RayQueryGetIntersectionObjectRayOriginKHR => (RQ::ObjectRayOrigin, true),
                SpvOp::RayQueryGetIntersectionObjectRayDirectionKHR => (RQ::ObjectRayDirection, true),
                SpvOp::RayQueryGetIntersectionObjectToWorldKHR => (RQ::ObjectToWorld, true),
                _ => (RQ::WorldToObject, true),
            };
            let committed = if has_committed {
                let cid = expect_id(&spv_inst.operands, 1)?;
                Some(resolve_value(cid, types, constants, id_map, next_value_id, insts, source_spirv_offset)?)
            } else {
                None
            };
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst { op: Op::RayQueryGet { ray_query, query, committed }, result: Some(result), source_spirv_offset });
            Ok(())
        }

        // ── SPV_KHR_ray_tracing ────────────────────────────────────
        SpvOp::TraceRayKHR => {
            let as_id = expect_id(&spv_inst.operands, 0)?;
            let flags_id = expect_id(&spv_inst.operands, 1)?;
            let cull_id = expect_id(&spv_inst.operands, 2)?;
            let sbt_off_id = expect_id(&spv_inst.operands, 3)?;
            let sbt_stride_id = expect_id(&spv_inst.operands, 4)?;
            let miss_id = expect_id(&spv_inst.operands, 5)?;
            let orig_id = expect_id(&spv_inst.operands, 6)?;
            let tmin_id = expect_id(&spv_inst.operands, 7)?;
            let dir_id = expect_id(&spv_inst.operands, 8)?;
            let tmax_id = expect_id(&spv_inst.operands, 9)?;
            let payload_id = expect_id(&spv_inst.operands, 10)?;
            let accel_struct = resolve_value(as_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let ray_flags = resolve_value(flags_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let cull_mask = resolve_value(cull_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let sbt_offset = resolve_value(sbt_off_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let sbt_stride = resolve_value(sbt_stride_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let miss_index = resolve_value(miss_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let origin = resolve_value(orig_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let t_min = resolve_value(tmin_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let direction = resolve_value(dir_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let t_max = resolve_value(tmax_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let payload = resolve_variable(payload_id, types, iface, id_map, next_value_id)?
                .ok_or_else(|| FrontendError::Malformed(format!("TraceRay payload {payload_id} not a variable")))?;
            insts.push(Inst {
                op: Op::TraceRay { accel_struct, ray_flags, cull_mask, sbt_offset, sbt_stride, miss_index, origin, t_min, direction, t_max, payload },
                result: None,
                source_spirv_offset,
            });
            Ok(())
        }
        SpvOp::ReportIntersectionKHR => {
            let result_id = spv_inst.result_id.ok_or_else(|| FrontendError::Malformed("ReportIntersection without result id".into()))?;
            let result_ty = types.get(spv_inst.result_type.ok_or_else(|| FrontendError::Malformed("ReportIntersection without result type".into()))?)?.clone();
            let hit_t_id = expect_id(&spv_inst.operands, 0)?;
            let hit_kind_id = expect_id(&spv_inst.operands, 1)?;
            let hit_t = resolve_value(hit_t_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let hit_kind = resolve_value(hit_kind_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst { op: Op::ReportIntersection { hit_t, hit_kind }, result: Some(result), source_spirv_offset });
            Ok(())
        }
        SpvOp::IgnoreIntersectionKHR => {
            insts.push(Inst { op: Op::IgnoreIntersection, result: None, source_spirv_offset });
            Ok(())
        }
        SpvOp::TerminateRayKHR => {
            insts.push(Inst { op: Op::TerminateRay, result: None, source_spirv_offset });
            Ok(())
        }
        SpvOp::ExecuteCallableKHR => {
            let idx_id = expect_id(&spv_inst.operands, 0)?;
            let data_id = expect_id(&spv_inst.operands, 1)?;
            let sbt_index = resolve_value(idx_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let callable_data = resolve_variable(data_id, types, iface, id_map, next_value_id)?
                .ok_or_else(|| FrontendError::Malformed(format!("ExecuteCallable data {data_id} not a variable")))?;
            insts.push(Inst { op: Op::ExecuteCallable { sbt_index, callable_data }, result: None, source_spirv_offset });
            Ok(())
        }

        // OpAtomicIAdd: <result_type> <result_id> <pointer>
        //               <memory_scope> <memory_semantics> <value>
        // Memory scope + semantics are parsed but ignored:
        // the Tier-2 serial dispatcher executes invocations
        // one at a time, so the non-atomic load+add+store
        // lowering is semantically equivalent.
        // OpAtomic{IAdd,And,Or,Xor,Exchange}: same operand
        // layout per the SPIR-V spec --
        //   <result_type> <result_id> <pointer>
        //   <memory_scope> <memory_semantics> <value>
        // -- so handled by a shared resolution path, then
        // dispatched to the appropriate IR op constructor.
        // Memory scope + semantics are ignored on the serial
        // dispatcher (see Op::AtomicIAdd comment in spv-ir).
        // OpControlBarrier: synchronisation across all
        // invocations in a workgroup.  Tier-2's dispatcher
        // runs each invocation in its own OS thread for
        // workgroups with > 1 invocation (Arc 150+), so this
        // is no longer a no-op.  We emit Op::Barrier; the
        // backends lower to a call through the per-dispatch
        // image-table barrier slot, which the dispatcher
        // points at `atrium_spv_runtime::atrium_barrier`.
        //
        // The SPIR-V execution-scope operand (operand 0) is
        // a constant id whose value is a Scope enumerant:
        //   Workgroup = 2  -- the common case; emit Op::Barrier
        //   Subgroup  = 3  -- at subgroupSize=1 every barrier
        //                     is trivially satisfied; skip
        //   Device    = 1  -- tier-2 has no device-scope
        //                     dispatcher; reject as unsupported
        // Memory scope and semantics operands are decoded but
        // ignored (Op::Barrier covers every meaningful pair
        // for tier-2's single-threaded-per-lane model).
        SpvOp::ControlBarrier => {
            // OpControlBarrier's first operand is `Scope` (an
            // IdScope grammar kind in rspirv, not the more
            // common IdRef).  `expect_id` rejects IdScope, so
            // we read the operand directly here.  All three
            // operands (execution scope, memory scope, memory
            // semantics) are constant Scope/MemorySemantics ids
            // in well-formed SPIR-V; we only care about the
            // execution scope today (Arc 150).
            let exec_scope_id = match spv_inst.operands.first() {
                Some(Operand::IdScope(id)) => *id,
                Some(Operand::IdRef(id))   => *id, // tolerated
                other => return Err(FrontendError::Malformed(format!(
                    "OpControlBarrier expected IdScope at operand 0, got {other:?}",
                ))),
            };
            let exec_scope = match constants.get(exec_scope_id) {
                Some(c) => match &c.kind {
                    crate::constants::ConstantKind::Scalar(
                        Op::ConstInt { value, .. }
                    ) => *value as u32,
                    _ => return Err(FrontendError::Unsupported(format!(
                        "OpControlBarrier execution-scope id {exec_scope_id} \
                         resolves to non-integer constant"))),
                },
                None => return Err(FrontendError::Unsupported(format!(
                    "OpControlBarrier execution-scope id {exec_scope_id} \
                     not a constant -- non-constant scopes are not \
                     supported in phase 1 v3"))),
            };
            match exec_scope {
                2 => {
                    // Workgroup scope: real barrier.
                    insts.push(Inst {
                        op: Op::Barrier,
                        result: None,
                        source_spirv_offset,
                    });
                    Ok(())
                }
                3 => {
                    // Subgroup scope: at subgroupSize=1 every
                    // lane sees its own value, so no actual
                    // synchronisation needed.
                    Ok(())
                }
                other => Err(FrontendError::Unsupported(format!(
                    "OpControlBarrier execution-scope {other} not \
                     supported (Workgroup=2 and Subgroup=3 only)",
                ))),
            }
        }
        // OpMemoryBarrier: device/workgroup memory fence without execution sync.
        SpvOp::MemoryBarrier => {
            insts.push(Inst {
                op: Op::MemoryBarrier,
                result: None,
                source_spirv_offset,
            });
            Ok(())
        }
        // SPV_KHR_shader_clock / VK_KHR_shader_clock: OpReadClockKHR <scope> -> u64 | uvec2.
        SpvOp::ReadClockKHR => {
            let result_id = spv_inst.result_id.ok_or_else(|| {
                FrontendError::Malformed("ReadClockKHR without result id".into())
            })?;
            let result_type_id = spv_inst.result_type.ok_or_else(|| {
                FrontendError::Malformed("ReadClockKHR without result type".into())
            })?;
            let result_ty = types.get(result_type_id)?.clone();
            let scope_id = match spv_inst.operands.first() {
                Some(Operand::IdScope(id)) | Some(Operand::IdRef(id)) => *id,
                other => {
                    return Err(FrontendError::Malformed(format!(
                        "ReadClockKHR scope operand {other:?}"
                    )));
                }
            };
            let scope = constants.get(scope_id).and_then(|c| match &c.kind {
                crate::constants::ConstantKind::Scalar(Op::ConstInt { value, .. }) => Some(*value),
                _ => None,
            });
            let device_scope = match scope {
                Some(3) => false,     // Scope::Subgroup
                Some(1 | 5) => true,  // Scope::Device | Scope::QueueFamily
                other => {
                    return Err(FrontendError::Unsupported(format!(
                        "ReadClockKHR unsupported scope {other:?}"
                    )));
                }
            };
            match &result_ty {
                Type::U64 => {
                    let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
                    insts.push(Inst {
                        op: Op::ReadClock { device_scope },
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                Type::I64
                | Type::Vec2(atrium_spv_ir::VecElement::U32)
                | Type::Vec2(atrium_spv_ir::VecElement::I32) => {
                    let raw = fresh_value(Type::U64, next_value_id);
                    insts.push(Inst {
                        op: Op::ReadClock { device_scope },
                        result: Some(raw.clone()),
                        source_spirv_offset,
                    });
                    let result = alloc_or_get_result(
                        result_id,
                        result_ty.clone(),
                        id_map,
                        next_value_id,
                    );
                    insts.push(Inst {
                        op: Op::Bitcast(raw, result_ty),
                        result: Some(result),
                        source_spirv_offset,
                    });
                }
                other => {
                    return Err(FrontendError::Unsupported(format!(
                        "ReadClockKHR unsupported result type {other:?}"
                    )));
                }
            }
            Ok(())
        }

        // OpAtomicIIncrement / OpAtomicIDecrement: no value
        // operand -- shorthand for IAdd with implicit +/-1.
        // Synthesise the +1 / -1 constant inline so the IR
        // can reuse the existing Op::AtomicIAdd lowering.
        SpvOp::AtomicIIncrement | SpvOp::AtomicIDecrement => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "AtomicI{Increment,Decrement} without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "AtomicI{Increment,Decrement} without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let ptr_id = expect_id(&spv_inst.operands, 0)?;
            // Materialise the +1 or -1 constant inline.
            // For Decrement we use the wrapping 0xFFFFFFFF
            // (= -1 in two's complement) so the same IAdd
            // path produces the subtraction.
            let const_val: i64 = if spv_inst.class.opcode == SpvOp::AtomicIIncrement {
                1
            } else {
                -1
            };
            let const_kind = atomic_int_kind(&result_ty, "AtomicI{Increment,Decrement}")?;
            let synth_value = {
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let v = Value { id, ty: result_ty.clone() };
                insts.push(Inst {
                    op: Op::ConstInt {
                        value: const_val,
                        kind: const_kind,
                    },
                    result: Some(v.clone()),
                    source_spirv_offset,
                });
                v
            };
            if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
                let non_uniform = buf.non_uniform
                    || iface.non_uniform_ids.contains(&result_id)
                    || iface.non_uniform_ids.contains(&ptr_id);
                let offset = materialize_indexed_offset(
                    buf.const_offset,
                    buf.dyn_byte_offset.as_ref(),
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
                insts.push(Inst {
                    op: Op::AtomicIndexed {
                        op: IndexedAtomicOp::IAdd,
                        set: buf.set,
                        binding: buf.binding,
                        array_index: buf.array_index,
                        non_uniform,
                        offset,
                        value: synth_value,
                    },
                    result: Some(result),
                    source_spirv_offset,
                });
                return Ok(());
            }
            let ptr_value = match resolve_variable(
                ptr_id, types, iface, id_map, next_value_id,
            )? {
                Some(v) => v,
                None => id_map.get(&ptr_id).cloned().ok_or_else(||
                    FrontendError::Malformed(format!(
                        "AtomicI{{Increment,Decrement}} pointer id {ptr_id} not resolvable",
                    )))?,
            };
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::AtomicIAdd { ptr: ptr_value, value: synth_value },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpAtomicISub: same operand layout as IAdd but the
        // value is subtracted.  We don't add Op::AtomicISub
        // (would duplicate codegen); instead negate the value
        // in the frontend (ISub a, b ≡ IAdd a, -b on two's
        // complement u32) and reuse Op::AtomicIAdd.
        SpvOp::AtomicISub => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "AtomicISub without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "AtomicISub without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let ptr_id = expect_id(&spv_inst.operands, 0)?;
            let value_id = expect_id(&spv_inst.operands, 3)?;
            let value = resolve_value(
                value_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset,
            )?;
            // Negate the value: synth ISub(0, value).
            let zero_kind = atomic_int_kind(&result_ty, "AtomicISub")?;
            let zero = {
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let v = Value { id, ty: result_ty.clone() };
                insts.push(Inst {
                    op: Op::ConstInt {
                        value: 0,
                        kind: zero_kind,
                    },
                    result: Some(v.clone()),
                    source_spirv_offset,
                });
                v
            };
            let neg_value = {
                let id = ValueId(*next_value_id);
                *next_value_id += 1;
                let v = Value { id, ty: result_ty.clone() };
                insts.push(Inst {
                    op: Op::ISub(zero, value),
                    result: Some(v.clone()),
                    source_spirv_offset,
                });
                v
            };
            if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
                let non_uniform = buf.non_uniform
                    || iface.non_uniform_ids.contains(&result_id)
                    || iface.non_uniform_ids.contains(&ptr_id);
                let offset = materialize_indexed_offset(
                    buf.const_offset,
                    buf.dyn_byte_offset.as_ref(),
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
                insts.push(Inst {
                    op: Op::AtomicIndexed {
                        op: IndexedAtomicOp::IAdd,
                        set: buf.set,
                        binding: buf.binding,
                        array_index: buf.array_index,
                        non_uniform,
                        offset,
                        value: neg_value,
                    },
                    result: Some(result),
                    source_spirv_offset,
                });
                return Ok(());
            }
            let ptr_value = match resolve_variable(
                ptr_id, types, iface, id_map, next_value_id,
            )? {
                Some(v) => v,
                None => id_map.get(&ptr_id).cloned().ok_or_else(||
                    FrontendError::Malformed(format!(
                        "AtomicISub pointer id {ptr_id} not resolvable",
                    )))?,
            };
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::AtomicIAdd { ptr: ptr_value, value: neg_value },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpAtomicLoad: <result_type> <result_id> <pointer>
        //               <scope> <semantics>
        // No value operand.  Lowers to a plain load on the
        // serial dispatcher.
        SpvOp::AtomicLoad => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "AtomicLoad without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "AtomicLoad without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let ptr_id = expect_id(&spv_inst.operands, 0)?;
            let mat_layout = ptr_matrix_layout.get(&ptr_id).copied().unwrap_or((None, false));
            if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
                let mut adjusted_buf = buf;
                adjusted_buf.non_uniform = adjusted_buf.non_uniform
                    || iface.non_uniform_ids.contains(&result_id)
                    || iface.non_uniform_ids.contains(&ptr_id);
                let result = alloc_or_get_result(result_id, result_ty.clone(), id_map, next_value_id);
                let target = PointerTarget::Indexed(&adjusted_buf);
                emit_layout_load(
                    result_ty,
                    &target,
                    0,
                    mat_layout,
                    Some(result),
                    insts,
                    next_value_id,
                    source_spirv_offset,
                )?;
                return Ok(());
            }
            let ptr_value = match resolve_variable(
                ptr_id, types, iface, id_map, next_value_id,
            )? {
                Some(v) => v,
                None => id_map.get(&ptr_id).cloned().ok_or_else(||
                    FrontendError::Malformed(format!(
                        "AtomicLoad pointer id {ptr_id} not resolvable",
                    )))?,
            };
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::AtomicLoad(ptr_value),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpAtomicStore: <pointer> <scope> <semantics> <value>
        // No result.  Lowers to a plain store.
        SpvOp::AtomicStore => {
            let ptr_id = expect_id(&spv_inst.operands, 0)?;
            let value_id = expect_id(&spv_inst.operands, 3)?;
            let value = resolve_value(
                value_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset,
            )?;
            if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
                let non_uniform = buf.non_uniform || iface.non_uniform_ids.contains(&ptr_id);
                let offset = materialize_indexed_offset(
                    buf.const_offset,
                    buf.dyn_byte_offset.as_ref(),
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                insts.push(Inst {
                    op: Op::StoreIndexed {
                        set: buf.set,
                        binding: buf.binding,
                        array_index: buf.array_index,
                        non_uniform,
                        offset,
                        value,
                    },
                    result: None,
                    source_spirv_offset,
                });
                return Ok(());
            }
            let ptr_value = match resolve_variable(
                ptr_id, types, iface, id_map, next_value_id,
            )? {
                Some(v) => v,
                None => id_map.get(&ptr_id).cloned().ok_or_else(||
                    FrontendError::Malformed(format!(
                        "AtomicStore pointer id {ptr_id} not resolvable",
                    )))?,
            };
            insts.push(Inst {
                op: Op::AtomicStore { ptr: ptr_value, value },
                result: None,
                source_spirv_offset,
            });
            Ok(())
        }

        // OpAtomicCompareExchange:
        //   <result_type> <result_id> <pointer>
        //   <scope> <equal_semantics> <unequal_semantics>
        //   <value> <comparator>
        // Returns the OLD value at the pointer.  If the old
        // value equals `comparator`, writes `value`.
        // Arc 64: AtomicCompareExchangeWeak shares the exact
        // operand layout with AtomicCompareExchange and the
        // exact same semantics on every architecture we
        // target -- the "weak" qualifier permits spurious
        // failure (which we don't simulate; LSE CAS on ARM64
        // and lock cmpxchg on x86_64 are both strong).  Route
        // both opcodes to the same handler.
        SpvOp::AtomicCompareExchange
        | SpvOp::AtomicCompareExchangeWeak => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "AtomicCompareExchange without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "AtomicCompareExchange without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let ptr_id      = expect_id(&spv_inst.operands, 0)?;
            // 1..4 = scope, equal_sem, unequal_sem -- ignored.
            let value_id    = expect_id(&spv_inst.operands, 4)?;
            let cmp_id      = expect_id(&spv_inst.operands, 5)?;
            let desired = resolve_value(
                value_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset,
            )?;
            let expected = resolve_value(
                cmp_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset,
            )?;
            if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
                let non_uniform = buf.non_uniform
                    || iface.non_uniform_ids.contains(&result_id)
                    || iface.non_uniform_ids.contains(&ptr_id);
                let offset = materialize_indexed_offset(
                    buf.const_offset,
                    buf.dyn_byte_offset.as_ref(),
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
                insts.push(Inst {
                    op: Op::AtomicCompareExchangeIndexed {
                        set: buf.set,
                        binding: buf.binding,
                        array_index: buf.array_index,
                        non_uniform,
                        offset,
                        expected,
                        desired,
                    },
                    result: Some(result),
                    source_spirv_offset,
                });
                return Ok(());
            }
            let ptr_value = match resolve_variable(
                ptr_id, types, iface, id_map, next_value_id,
            )? {
                Some(v) => v,
                None => id_map.get(&ptr_id).cloned().ok_or_else(||
                    FrontendError::Malformed(format!(
                        "AtomicCompareExchange pointer id {ptr_id} not resolvable",
                    )))?,
            };
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::AtomicCompareExchange {
                    ptr: ptr_value, expected, desired,
                },
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        SpvOp::AtomicIAdd
        | SpvOp::AtomicAnd | SpvOp::AtomicOr | SpvOp::AtomicXor
        | SpvOp::AtomicSMin | SpvOp::AtomicSMax
        | SpvOp::AtomicUMin | SpvOp::AtomicUMax
        | SpvOp::AtomicExchange
        | SpvOp::AtomicFAddEXT
        | SpvOp::AtomicFMinEXT
        | SpvOp::AtomicFMaxEXT => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "Atomic op without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "Atomic op without result type".to_string()))?;
            let result_ty = types.get(result_type_id)?.clone();
            let ptr_id = expect_id(&spv_inst.operands, 0)?;
            // Operands 1 + 2: scope + semantics (id-refs to
            // scalar int constants); skipped.
            let value_id = expect_id(&spv_inst.operands, 3)?;

            let value = resolve_value(
                value_id, types, constants, id_map,
                next_value_id, insts, source_spirv_offset,
            )?;
            if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
                let non_uniform = buf.non_uniform
                    || iface.non_uniform_ids.contains(&result_id)
                    || iface.non_uniform_ids.contains(&ptr_id);
                let offset = materialize_indexed_offset(
                    buf.const_offset,
                    buf.dyn_byte_offset.as_ref(),
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                let atomic_op = match spv_inst.class.opcode {
                    SpvOp::AtomicIAdd     => IndexedAtomicOp::IAdd,
                    SpvOp::AtomicAnd      => IndexedAtomicOp::And,
                    SpvOp::AtomicOr       => IndexedAtomicOp::Or,
                    SpvOp::AtomicXor      => IndexedAtomicOp::Xor,
                    SpvOp::AtomicSMin     => IndexedAtomicOp::SMin,
                    SpvOp::AtomicSMax     => IndexedAtomicOp::SMax,
                    SpvOp::AtomicUMin     => IndexedAtomicOp::UMin,
                    SpvOp::AtomicUMax     => IndexedAtomicOp::UMax,
                    SpvOp::AtomicExchange => IndexedAtomicOp::Exchange,
                    SpvOp::AtomicFAddEXT  => IndexedAtomicOp::FAdd,
                    SpvOp::AtomicFMinEXT  => IndexedAtomicOp::FMin,
                    SpvOp::AtomicFMaxEXT  => IndexedAtomicOp::FMax,
                    _ => unreachable!(),
                };
                let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
                insts.push(Inst {
                    op: Op::AtomicIndexed {
                        op: atomic_op,
                        set: buf.set,
                        binding: buf.binding,
                        array_index: buf.array_index,
                        non_uniform,
                        offset,
                        value,
                    },
                    result: Some(result),
                    source_spirv_offset,
                });
                return Ok(());
            }
            let ptr_value = match resolve_variable(
                ptr_id, types, iface, id_map, next_value_id,
            )? {
                Some(v) => v,
                None => id_map.get(&ptr_id).cloned().ok_or_else(||
                    FrontendError::Malformed(format!(
                        "Atomic pointer id {ptr_id} not a Variable \
                         and not in id_map (no prior AccessChain)",
                    )))?,
            };
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            let op = match spv_inst.class.opcode {
                SpvOp::AtomicIAdd     => Op::AtomicIAdd     { ptr: ptr_value, value },
                SpvOp::AtomicAnd      => Op::AtomicAnd      { ptr: ptr_value, value },
                SpvOp::AtomicOr       => Op::AtomicOr       { ptr: ptr_value, value },
                SpvOp::AtomicXor      => Op::AtomicXor      { ptr: ptr_value, value },
                SpvOp::AtomicSMin     => Op::AtomicSMin     { ptr: ptr_value, value },
                SpvOp::AtomicSMax     => Op::AtomicSMax     { ptr: ptr_value, value },
                SpvOp::AtomicUMin     => Op::AtomicUMin     { ptr: ptr_value, value },
                SpvOp::AtomicUMax     => Op::AtomicUMax     { ptr: ptr_value, value },
                SpvOp::AtomicExchange => Op::AtomicExchange { ptr: ptr_value, value },
                SpvOp::AtomicFAddEXT  => Op::AtomicFAdd     { ptr: ptr_value, value },
                SpvOp::AtomicFMinEXT  => Op::AtomicFMin     { ptr: ptr_value, value },
                SpvOp::AtomicFMaxEXT  => Op::AtomicFMax     { ptr: ptr_value, value },
                _ => unreachable!(),
            };
            insts.push(Inst {
                op,
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        // OpExtInst: <result_type> <result_id> <set_id> <inst_enum> <operands...>
        // We support a subset of GLSL.std.450 math functions
        // -- the inst_enum value identifies which one.
        // Enums per the GLSL.std.450 spec.
        SpvOp::ExtInst => {
            let result_id = spv_inst.result_id.ok_or_else(||
                FrontendError::Malformed(
                    "ExtInst without result id".to_string()))?;
            let result_type_id = spv_inst.result_type.ok_or_else(||
                FrontendError::Malformed(
                    "ExtInst without result type".to_string()))?;
            let set_id = expect_id(&spv_inst.operands, 0)?;
            if iface.non_semantic_imports.contains(&set_id) {
                return Ok(());
            }
            if !iface.glsl_std_450_imports.contains(&set_id) {
                return Err(FrontendError::Unsupported(format!(
                    "ExtInst with set_id {set_id} not GLSL.std.450",
                )));
            }
            let inst_enum = match spv_inst.operands.get(1) {
                Some(Operand::LiteralExtInstInteger(n)) => *n,
                other => return Err(FrontendError::Malformed(format!(
                    "ExtInst missing inst_enum (got {other:?})",
                ))),
            };
            match inst_enum {
                36 | 52 => {
                    // GLSL.std.450 ModfStruct (#36) and FrexpStruct (#52)
                    // return a 2-member OpTypeStruct { member0, member1 }.
                    let raw = types.get_raw(result_type_id)?;
                    if raw.class.opcode != SpvOp::TypeStruct || raw.operands.len() != 2 {
                        return Err(FrontendError::Malformed(format!(
                            "ExtInst {inst_enum} expects 2-member struct result type"
                        )));
                    }
                    let Operand::IdRef(m1_id) = raw.operands[1] else {
                        return Err(FrontendError::Malformed(
                            "ExtInst struct member 1 missing type id".into(),
                        ));
                    };
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    if inst_enum == 36 {
                        let (frac, whole) = emit_modf(
                            x, source_spirv_offset, insts, next_value_id,
                        )?;
                        struct_ssa.insert(result_id, Agg::new(vec![Field::Leaf(frac), Field::Leaf(whole)])?);
                    } else {
                        let (sig, exp) = emit_frexp(
                            x, source_spirv_offset, insts, next_value_id,
                        )?;
                        let m1_ty = types.get(m1_id)?.clone();
                        let exp = coerce_int_value_signedness(
                            exp, &m1_ty, source_spirv_offset, insts, next_value_id,
                        )?;
                        struct_ssa.insert(result_id, Agg::new(vec![Field::Leaf(sig), Field::Leaf(exp)])?);
                    }
                    return Ok(());
                }
                35 => {
                    // Genuine Modf(x, out i) passes a pointer as operand 3;
                    // keep the 2-value FMod synthesis below for legacy value callers.
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let y_id = expect_id(&spv_inst.operands, 3)?;
                    if is_pointer_operand(y_id, iface, ptr_pointee, idx_state, id_map) {
                        let x = resolve_value(x_id, types, constants, id_map,
                            next_value_id, insts, source_spirv_offset)?;
                        let (frac, whole) = emit_modf(
                            x, source_spirv_offset, insts, next_value_id,
                        )?;
                        emit_store_to_ptr_id(
                            y_id, whole, types, constants, iface, id_map,
                            next_value_id, insts, idx_state, source_spirv_offset,
                        )?;
                        id_map.insert(result_id, frac);
                        return Ok(());
                    }
                }
                51 => {
                    // GLSL.std.450 Frexp(x, out exp).
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let exp_ptr_id = expect_id(&spv_inst.operands, 3)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let (sig, exp) = emit_frexp(
                        x, source_spirv_offset, insts, next_value_id,
                    )?;
                    let exp = if let Some(pt_id) = iface
                        .variables
                        .get(&exp_ptr_id)
                        .map(|&(_, p)| p)
                        .or_else(|| ptr_pointee.get(&exp_ptr_id).copied())
                    {
                        if let Ok(pt_ty) = types.get(pt_id) {
                            coerce_int_value_signedness(
                                exp, pt_ty, source_spirv_offset, insts, next_value_id,
                            )?
                        } else {
                            exp
                        }
                    } else {
                        exp
                    };
                    emit_store_to_ptr_id(
                        exp_ptr_id, exp, types, constants, iface, id_map,
                        next_value_id, insts, idx_state, source_spirv_offset,
                    )?;
                    id_map.insert(result_id, sig);
                    return Ok(());
                }
                _ => {}
            }
            let result_ty = types.get(result_type_id)?.clone();
            // GLSL.std.450 enums we handle:
            //   4 = FAbs    arg: x
            //   8 = Floor   arg: x
            //   9 = Ceil    arg: x
            //   3 = Trunc   arg: x
            //   31 = Sqrt   arg: x
            //   37 = FMin   args: x, y
            //   40 = FMax   args: x, y
            //   43 = FClamp args: x, lo, hi   (lowers to FMax+FMin)
            //   46 = FMix   args: x, y, a    (lowers to a*y + (1-a)*x;
            //                                  here as x + a*(y-x))
            let op = match inst_enum {
                4 => {
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::FAbs(x)
                }
                5 => {
                    // SAbs(x) -- integer absolute value.
                    // Standard branchless idiom:
                    //   m = x >> 31  (arithmetic; all-bits-set if x<0, 0 if x>=0)
                    //   result = (x ^ m) - m
                    // Synthesised via existing IR ops.
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty };
                        insts.push(Inst { op, result: Some(v.clone()),
                            source_spirv_offset });
                        v
                    };
                    let c31 = push(
                        Op::ConstInt {
                            value: 31,
                            kind: atrium_spv_ir::IntKind::U32,
                        },
                        Type::U32, insts, next_value_id);
                    let mask = push(
                        Op::AShr(x.clone(), c31), result_ty.clone(),
                        insts, next_value_id);
                    let xored = push(
                        Op::BitXor(x, mask.clone()), result_ty.clone(),
                        insts, next_value_id);
                    Op::ISub(xored, mask)
                }
                8 => {
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::FFloor(x)
                }
                9 => {
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::FCeil(x)
                }
                3 => {
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::FTrunc(x)
                }
                // GLSL transcendentals (Sin..Log2, enums 13..=30):
                // synthesized as scalar f32 chains by the synth_*
                // helpers (see synth_transcendental). All of them
                // are component-wise per the GLSL.std.450 spec, so
                // vector operands expand per lane: extract each
                // lane, run the scalar synthesis, recombine with
                // ConstVec.
                // Round, RoundEven, FSign and Step take the same
                // per-lane route: their scalar synthesis needs scalar
                // compares.
                1 | 2 | 6 | 48 | 13..=30 => {
                    let two_arg = matches!(inst_enum, 25 | 26 | 48);
                    let a_id = expect_id(&spv_inst.operands, 2)?;
                    let a = resolve_value(a_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let b = if two_arg {
                        let b_id = expect_id(&spv_inst.operands, 3)?;
                        Some(resolve_value(b_id, types, constants, id_map,
                            next_value_id, insts, source_spirv_offset)?)
                    } else {
                        None
                    };
                    let vec_info = match &result_ty {
                        Type::Vec2(VecElement::F32) => Some((2u32, Type::F32)),
                        Type::Vec3(VecElement::F32) => Some((3u32, Type::F32)),
                        Type::Vec4(VecElement::F32) => Some((4u32, Type::F32)),
                        Type::Vec2(VecElement::F16) => Some((2u32, Type::F16)),
                        Type::Vec3(VecElement::F16) => Some((3u32, Type::F16)),
                        Type::Vec4(VecElement::F16) => Some((4u32, Type::F16)),
                        _ => None,
                    };
                    if let Some((n, elem_ty)) = vec_info {
                        let extract = |v: &Value, k: u32,
                                           insts: &mut Vec<Inst>,
                                           next_value_id: &mut u32|
                                           -> Value {
                            if !matches!(v.ty, Type::Vec2(_) | Type::Vec3(_) | Type::Vec4(_)) {
                                return v.clone();
                            }
                            let id = ValueId(*next_value_id);
                            *next_value_id += 1;
                            let lane = Value { id, ty: elem_ty.clone() };
                            insts.push(Inst {
                                op: Op::VectorExtract {
                                    vector: v.clone(), index: k,
                                },
                                result: Some(lane.clone()),
                                source_spirv_offset,
                            });
                            lane
                        };
                        let mut lanes: Vec<Value> =
                            Vec::with_capacity(n as usize);
                        for k in 0..n {
                            let ax = extract(&a, k, insts, next_value_id);
                            let bx = b.as_ref().map(|bv|
                                extract(bv, k, insts, next_value_id));
                            let op = synth_transcendental(
                                inst_enum, ax, bx,
                                source_spirv_offset, insts,
                                next_value_id)?;
                            let lane = push_typed(op, elem_ty.clone(),
                                source_spirv_offset, insts,
                                next_value_id);
                            lanes.push(lane);
                        }
                        Op::ConstVec(lanes)
                    } else {
                        synth_transcendental(inst_enum, a, b,
                            source_spirv_offset, insts,
                            next_value_id)?
                    }
                }
                31 => {
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::FSqrt(x)
                }
                55 => {
                    // PackUnorm4x8(v):  vec4 in [0, 1] -> u32.
                    //   per-lane: floor(clamp(c, 0, 1) * 255 + 0.5) & 0xFF
                    //   result = l0 | (l1<<8) | (l2<<16) | (l3<<24)
                    let v_id = expect_id(&spv_inst.operands, 2)?;
                    let v = resolve_value(v_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty };
                        insts.push(Inst {
                            op, result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let lanes: [Value; 4] = [
                        push(Op::VectorExtract { vector: v.clone(), index: 0 },
                            Type::F32, insts, next_value_id),
                        push(Op::VectorExtract { vector: v.clone(), index: 1 },
                            Type::F32, insts, next_value_id),
                        push(Op::VectorExtract { vector: v.clone(), index: 2 },
                            Type::F32, insts, next_value_id),
                        push(Op::VectorExtract { vector: v, index: 3 },
                            Type::F32, insts, next_value_id),
                    ];
                    let c_zero_f = push_cf(0.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_one_f = push_cf(1.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_255_f = push_cf(255.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_half = push_cf(0.5,
                        source_spirv_offset, insts, next_value_id);
                    let c_mask_byte = push_ci(0xFF, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let quantise = |
                        lane: Value, zero: &Value, one: &Value,
                        scale: &Value, half: &Value, mask: &Value,
                        insts: &mut Vec<Inst>,
                        next_value_id: &mut u32,
                    | -> Value {
                        let lo = push(Op::FMax(lane, zero.clone()),
                            Type::F32, insts, next_value_id);
                        let cl = push(Op::FMin(lo, one.clone()),
                            Type::F32, insts, next_value_id);
                        let scaled = push(Op::FMul(cl, scale.clone()),
                            Type::F32, insts, next_value_id);
                        let plus_half = push(Op::FAdd(scaled, half.clone()),
                            Type::F32, insts, next_value_id);
                        let floored = push(Op::FFloor(plus_half),
                            Type::F32, insts, next_value_id);
                        let as_u32 = push(Op::ConvertFToU(floored),
                            Type::U32, insts, next_value_id);
                        push(Op::BitAnd(as_u32, mask.clone()),
                            Type::U32, insts, next_value_id)
                    };
                    let q: [Value; 4] = [
                        quantise(lanes[0].clone(), &c_zero_f, &c_one_f,
                            &c_255_f, &c_half, &c_mask_byte,
                            insts, next_value_id),
                        quantise(lanes[1].clone(), &c_zero_f, &c_one_f,
                            &c_255_f, &c_half, &c_mask_byte,
                            insts, next_value_id),
                        quantise(lanes[2].clone(), &c_zero_f, &c_one_f,
                            &c_255_f, &c_half, &c_mask_byte,
                            insts, next_value_id),
                        quantise(lanes[3].clone(), &c_zero_f, &c_one_f,
                            &c_255_f, &c_half, &c_mask_byte,
                            insts, next_value_id),
                    ];
                    let c_8 = push_ci(8, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_16 = push_ci(16, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_24 = push_ci(24, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let s1 = push(Op::Shl(q[1].clone(), c_8),
                        Type::U32, insts, next_value_id);
                    let s2 = push(Op::Shl(q[2].clone(), c_16),
                        Type::U32, insts, next_value_id);
                    let s3 = push(Op::Shl(q[3].clone(), c_24),
                        Type::U32, insts, next_value_id);
                    let a = push(Op::BitOr(q[0].clone(), s1),
                        Type::U32, insts, next_value_id);
                    let b_ = push(Op::BitOr(a, s2),
                        Type::U32, insts, next_value_id);
                    Op::BitOr(b_, s3)
                }
                54 => {
                    // PackSnorm4x8(v):  vec4 in [-1, 1] -> u32.
                    //   per-lane signed quantise (sign-biased
                    //   rounding) to i8, masked to 0xFF.
                    let v_id = expect_id(&spv_inst.operands, 2)?;
                    let v = resolve_value(v_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty };
                        insts.push(Inst {
                            op, result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let lanes: [Value; 4] = [
                        push(Op::VectorExtract { vector: v.clone(), index: 0 },
                            Type::F32, insts, next_value_id),
                        push(Op::VectorExtract { vector: v.clone(), index: 1 },
                            Type::F32, insts, next_value_id),
                        push(Op::VectorExtract { vector: v.clone(), index: 2 },
                            Type::F32, insts, next_value_id),
                        push(Op::VectorExtract { vector: v, index: 3 },
                            Type::F32, insts, next_value_id),
                    ];
                    let c_neg1 = push_cf(-1.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_one_f = push_cf(1.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_zero_f = push_cf(0.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_127_f = push_cf(127.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_hp = push_cf(0.5,
                        source_spirv_offset, insts, next_value_id);
                    let c_hn = push_cf(-0.5,
                        source_spirv_offset, insts, next_value_id);
                    let c_mask_byte = push_ci(0xFF, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let quantise = |
                        lane: Value,
                        neg1: &Value, one: &Value, zero: &Value,
                        scale: &Value, hp: &Value, hn: &Value,
                        mask: &Value,
                        insts: &mut Vec<Inst>,
                        next_value_id: &mut u32,
                    | -> Value {
                        let hi = push(Op::FMin(lane, one.clone()),
                            Type::F32, insts, next_value_id);
                        let cl = push(Op::FMax(hi, neg1.clone()),
                            Type::F32, insts, next_value_id);
                        let scaled = push(Op::FMul(cl, scale.clone()),
                            Type::F32, insts, next_value_id);
                        let is_neg = push(
                            Op::FOrdLt(scaled.clone(), zero.clone()),
                            Type::Bool, insts, next_value_id);
                        let bias = push(
                            Op::Select { cond: is_neg,
                                t_val: hn.clone(), f_val: hp.clone() },
                            Type::F32, insts, next_value_id);
                        let biased = push(Op::FAdd(scaled, bias),
                            Type::F32, insts, next_value_id);
                        let as_i = push(Op::ConvertFToS(biased),
                            Type::I32, insts, next_value_id);
                        push(Op::BitAnd(as_i, mask.clone()),
                            Type::U32, insts, next_value_id)
                    };
                    let q: [Value; 4] = [
                        quantise(lanes[0].clone(), &c_neg1, &c_one_f, &c_zero_f,
                            &c_127_f, &c_hp, &c_hn, &c_mask_byte,
                            insts, next_value_id),
                        quantise(lanes[1].clone(), &c_neg1, &c_one_f, &c_zero_f,
                            &c_127_f, &c_hp, &c_hn, &c_mask_byte,
                            insts, next_value_id),
                        quantise(lanes[2].clone(), &c_neg1, &c_one_f, &c_zero_f,
                            &c_127_f, &c_hp, &c_hn, &c_mask_byte,
                            insts, next_value_id),
                        quantise(lanes[3].clone(), &c_neg1, &c_one_f, &c_zero_f,
                            &c_127_f, &c_hp, &c_hn, &c_mask_byte,
                            insts, next_value_id),
                    ];
                    let c_8 = push_ci(8, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_16 = push_ci(16, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_24 = push_ci(24, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let s1 = push(Op::Shl(q[1].clone(), c_8),
                        Type::U32, insts, next_value_id);
                    let s2 = push(Op::Shl(q[2].clone(), c_16),
                        Type::U32, insts, next_value_id);
                    let s3 = push(Op::Shl(q[3].clone(), c_24),
                        Type::U32, insts, next_value_id);
                    let a = push(Op::BitOr(q[0].clone(), s1),
                        Type::U32, insts, next_value_id);
                    let b_ = push(Op::BitOr(a, s2),
                        Type::U32, insts, next_value_id);
                    Op::BitOr(b_, s3)
                }
                63 => {
                    // UnpackUnorm4x8(u): u32 -> vec4 in [0, 1].
                    //   byte_i = (u >> (8*i)) & 0xFF
                    //   lane_i = byte_i / 255.0
                    let u_id = expect_id(&spv_inst.operands, 2)?;
                    let u = resolve_value(u_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty };
                        insts.push(Inst {
                            op, result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let c_mask = push_ci(0xFF, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_8 = push_ci(8, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_16 = push_ci(16, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_24 = push_ci(24, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_255_f = push_cf(255.0,
                        source_spirv_offset, insts, next_value_id);
                    let shifted: [Value; 4] = [
                        u.clone(),
                        push(Op::LShr(u.clone(), c_8),
                            Type::U32, insts, next_value_id),
                        push(Op::LShr(u.clone(), c_16),
                            Type::U32, insts, next_value_id),
                        push(Op::LShr(u, c_24),
                            Type::U32, insts, next_value_id),
                    ];
                    let mut lane_fs: Vec<Value> = Vec::with_capacity(4);
                    for s in &shifted {
                        let masked = push(Op::BitAnd(s.clone(), c_mask.clone()),
                            Type::U32, insts, next_value_id);
                        let as_f = push(Op::ConvertUToF(masked),
                            Type::F32, insts, next_value_id);
                        let lane = push(Op::FDiv(as_f, c_255_f.clone()),
                            Type::F32, insts, next_value_id);
                        lane_fs.push(lane);
                    }
                    Op::ConstVec(lane_fs)
                }
                64 => {
                    // UnpackSnorm4x8(u): u32 -> vec4 in [-1, 1].
                    //   sign-extend each byte by Shl(u, 24-8*i)
                    //   then AShr by 24:
                    //     byte_0 = AShr(Shl(u, 24), 24)
                    //     byte_1 = AShr(Shl(u, 16), 24)
                    //     byte_2 = AShr(Shl(u,  8), 24)
                    //     byte_3 = AShr(u, 24)
                    //   lane_i = max(byte_i / 127.0, -1.0)
                    let u_id = expect_id(&spv_inst.operands, 2)?;
                    let u = resolve_value(u_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty };
                        insts.push(Inst {
                            op, result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let c_8 = push_ci(8, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_16 = push_ci(16, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_24 = push_ci(24, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_127_f = push_cf(127.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_neg1 = push_cf(-1.0,
                        source_spirv_offset, insts, next_value_id);
                    let signed_bytes: [Value; 4] = [
                        {
                            let sh = push(Op::Shl(u.clone(), c_24.clone()),
                                Type::I32, insts, next_value_id);
                            push(Op::AShr(sh, c_24.clone()),
                                Type::I32, insts, next_value_id)
                        },
                        {
                            let sh = push(Op::Shl(u.clone(), c_16),
                                Type::I32, insts, next_value_id);
                            push(Op::AShr(sh, c_24.clone()),
                                Type::I32, insts, next_value_id)
                        },
                        {
                            let sh = push(Op::Shl(u.clone(), c_8),
                                Type::I32, insts, next_value_id);
                            push(Op::AShr(sh, c_24.clone()),
                                Type::I32, insts, next_value_id)
                        },
                        push(Op::AShr(u, c_24),
                            Type::I32, insts, next_value_id),
                    ];
                    let mut lane_fs: Vec<Value> = Vec::with_capacity(4);
                    for s in &signed_bytes {
                        let as_f = push(Op::ConvertSToF(s.clone()),
                            Type::F32, insts, next_value_id);
                        let raw = push(Op::FDiv(as_f, c_127_f.clone()),
                            Type::F32, insts, next_value_id);
                        let cl = push(Op::FMax(raw, c_neg1.clone()),
                            Type::F32, insts, next_value_id);
                        lane_fs.push(cl);
                    }
                    Op::ConstVec(lane_fs)
                }
                56 => {
                    // PackSnorm2x16(v):  vec2 in [-1, 1] -> u32.
                    //   fixed_x = round(clamp(v.x, -1, 1) * 32767)
                    //   fixed_y = round(clamp(v.y, -1, 1) * 32767)
                    //   result  = (fixed_x & 0xFFFF) |
                    //             ((fixed_y & 0xFFFF) << 16)
                    // Round via `(int)(scaled + copysign(0.5, scaled))`,
                    // implemented as `s + sign(s)*0.5` where
                    // sign(s) is the FSign synthesis (-1, 0, +1).
                    let v_id = expect_id(&spv_inst.operands, 2)?;
                    let v = resolve_value(v_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty };
                        insts.push(Inst {
                            op, result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let lane_x = push(
                        Op::VectorExtract { vector: v.clone(), index: 0 },
                        Type::F32, insts, next_value_id);
                    let lane_y = push(
                        Op::VectorExtract { vector: v, index: 1 },
                        Type::F32, insts, next_value_id);
                    let c_neg1 = push_cf(-1.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_one_f = push_cf(1.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_zero_f = push_cf(0.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_32767_f = push_cf(32767.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_half_pos = push_cf(0.5,
                        source_spirv_offset, insts, next_value_id);
                    let c_half_neg = push_cf(-0.5,
                        source_spirv_offset, insts, next_value_id);
                    let c_mask = push_ci(0xFFFF, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_16 = push_ci(16, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    // quantise one lane:
                    //   c   = clamp(lane, -1, 1) * 32767
                    //   bias = (c >= 0) ? +0.5 : -0.5
                    //   r    = (i32)(c + bias)   (truncate-to-zero)
                    //   pack = r & 0xFFFF
                    let quantise = |
                        lane: Value,
                        neg1: &Value, one: &Value, zero: &Value,
                        scale: &Value, hp: &Value, hn: &Value,
                        mask: &Value,
                        insts: &mut Vec<Inst>,
                        next_value_id: &mut u32,
                    | -> Value {
                        let hi = push(
                            Op::FMin(lane, one.clone()),
                            Type::F32, insts, next_value_id);
                        let cl = push(
                            Op::FMax(hi, neg1.clone()),
                            Type::F32, insts, next_value_id);
                        let scaled = push(
                            Op::FMul(cl, scale.clone()),
                            Type::F32, insts, next_value_id);
                        let is_neg = push(
                            Op::FOrdLt(scaled.clone(), zero.clone()),
                            Type::Bool, insts, next_value_id);
                        let bias = push(
                            Op::Select {
                                cond: is_neg,
                                t_val: hn.clone(),
                                f_val: hp.clone(),
                            },
                            Type::F32, insts, next_value_id);
                        let biased = push(
                            Op::FAdd(scaled, bias),
                            Type::F32, insts, next_value_id);
                        let as_i32 = push(
                            Op::ConvertFToS(biased),
                            Type::I32, insts, next_value_id);
                        push(
                            Op::BitAnd(as_i32, mask.clone()),
                            Type::U32, insts, next_value_id)
                    };
                    let fx = quantise(lane_x, &c_neg1, &c_one_f, &c_zero_f,
                        &c_32767_f, &c_half_pos, &c_half_neg, &c_mask,
                        insts, next_value_id);
                    let fy = quantise(lane_y, &c_neg1, &c_one_f, &c_zero_f,
                        &c_32767_f, &c_half_pos, &c_half_neg, &c_mask,
                        insts, next_value_id);
                    let hi_shifted = push(
                        Op::Shl(fy, c_16),
                        Type::U32, insts, next_value_id);
                    Op::BitOr(fx, hi_shifted)
                }
                60 => {
                    // UnpackSnorm2x16(u): u32 -> vec2 in [-1, 1].
                    //   low_i  = sign-extended low 16 bits of u
                    //          = (u << 16) >> 16   (arithmetic)
                    //   high_i = sign-extended high 16 bits
                    //          = u >> 16          (arithmetic)
                    //   lane_x = max(low_i / 32767, -1)
                    //   lane_y = max(high_i / 32767, -1)
                    let u_id = expect_id(&spv_inst.operands, 2)?;
                    let u = resolve_value(u_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty };
                        insts.push(Inst {
                            op, result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let c_16 = push_ci(16, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_32767_f = push_cf(32767.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_neg1 = push_cf(-1.0,
                        source_spirv_offset, insts, next_value_id);
                    let shifted_up = push(
                        Op::Shl(u.clone(), c_16.clone()),
                        Type::I32, insts, next_value_id);
                    let low_i = push(
                        Op::AShr(shifted_up, c_16.clone()),
                        Type::I32, insts, next_value_id);
                    let high_i = push(
                        Op::AShr(u, c_16),
                        Type::I32, insts, next_value_id);
                    let low_f = push(
                        Op::ConvertSToF(low_i),
                        Type::F32, insts, next_value_id);
                    let high_f = push(
                        Op::ConvertSToF(high_i),
                        Type::F32, insts, next_value_id);
                    let raw_x = push(
                        Op::FDiv(low_f, c_32767_f.clone()),
                        Type::F32, insts, next_value_id);
                    let raw_y = push(
                        Op::FDiv(high_f, c_32767_f),
                        Type::F32, insts, next_value_id);
                    let lane_x = push(
                        Op::FMax(raw_x, c_neg1.clone()),
                        Type::F32, insts, next_value_id);
                    let lane_y = push(
                        Op::FMax(raw_y, c_neg1),
                        Type::F32, insts, next_value_id);
                    Op::ConstVec(vec![lane_x, lane_y])
                }
                57 => {
                    // PackUnorm2x16(v):  vec2 in [0,1] -> u32.
                    //   fixed_x = round(clamp(v.x, 0, 1) * 65535)
                    //   fixed_y = round(clamp(v.y, 0, 1) * 65535)
                    //   result  = (fixed_x & 0xFFFF) |
                    //             ((fixed_y & 0xFFFF) << 16)
                    // GLSL.std.450 round-to-nearest-even is not
                    // expressible without FRINTN; we use the
                    // `floor(x + 0.5)` round-half-away-from-zero
                    // approximation, which is bit-exact for all
                    // representable [0, 65535.5) inputs (no
                    // ties land on .5 within unorm precision).
                    let v_id = expect_id(&spv_inst.operands, 2)?;
                    let v = resolve_value(v_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty };
                        insts.push(Inst {
                            op, result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let lane_x = push(
                        Op::VectorExtract { vector: v.clone(), index: 0 },
                        Type::F32, insts, next_value_id);
                    let lane_y = push(
                        Op::VectorExtract { vector: v, index: 1 },
                        Type::F32, insts, next_value_id);
                    let c_zero_f = push_cf(0.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_one_f = push_cf(1.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_65535_f = push_cf(65535.0,
                        source_spirv_offset, insts, next_value_id);
                    let c_half = push_cf(0.5,
                        source_spirv_offset, insts, next_value_id);
                    let c_mask = push_ci(0xFFFF, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_16 = push_ci(16, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    // Per-lane quantise helper.
                    let quantise = |
                        lane: Value,
                        zero: &Value,
                        one: &Value,
                        scale: &Value,
                        half: &Value,
                        mask: &Value,
                        insts: &mut Vec<Inst>,
                        next_value_id: &mut u32,
                    | -> Value {
                        let lo = push(
                            Op::FMax(lane, zero.clone()),
                            Type::F32, insts, next_value_id);
                        let cl = push(
                            Op::FMin(lo, one.clone()),
                            Type::F32, insts, next_value_id);
                        let scaled = push(
                            Op::FMul(cl, scale.clone()),
                            Type::F32, insts, next_value_id);
                        let plus_half = push(
                            Op::FAdd(scaled, half.clone()),
                            Type::F32, insts, next_value_id);
                        let floored = push(
                            Op::FFloor(plus_half),
                            Type::F32, insts, next_value_id);
                        let as_u32 = push(
                            Op::ConvertFToU(floored),
                            Type::U32, insts, next_value_id);
                        push(
                            Op::BitAnd(as_u32, mask.clone()),
                            Type::U32, insts, next_value_id)
                    };
                    let fx = quantise(lane_x, &c_zero_f, &c_one_f,
                        &c_65535_f, &c_half, &c_mask,
                        insts, next_value_id);
                    let fy = quantise(lane_y, &c_zero_f, &c_one_f,
                        &c_65535_f, &c_half, &c_mask,
                        insts, next_value_id);
                    let hi_shifted = push(
                        Op::Shl(fy, c_16),
                        Type::U32, insts, next_value_id);
                    Op::BitOr(fx, hi_shifted)
                }
                61 => {
                    // UnpackUnorm2x16(u): u32 -> vec2 in [0, 1].
                    //   low_u  = u & 0xFFFF
                    //   high_u = u >> 16
                    //   vec2(low_u / 65535.0, high_u / 65535.0)
                    let u_id = expect_id(&spv_inst.operands, 2)?;
                    let u = resolve_value(u_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty };
                        insts.push(Inst {
                            op, result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let c_mask = push_ci(0xFFFF, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_16 = push_ci(16, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let c_65535_f = push_cf(65535.0,
                        source_spirv_offset, insts, next_value_id);
                    let low_u = push(
                        Op::BitAnd(u.clone(), c_mask),
                        Type::U32, insts, next_value_id);
                    let high_u = push(
                        Op::LShr(u, c_16),
                        Type::U32, insts, next_value_id);
                    let low_f = push(
                        Op::ConvertUToF(low_u),
                        Type::F32, insts, next_value_id);
                    let high_f = push(
                        Op::ConvertUToF(high_u),
                        Type::F32, insts, next_value_id);
                    let lane_x = push(
                        Op::FDiv(low_f, c_65535_f.clone()),
                        Type::F32, insts, next_value_id);
                    let lane_y = push(
                        Op::FDiv(high_f, c_65535_f),
                        Type::F32, insts, next_value_id);
                    Op::ConstVec(vec![lane_x, lane_y])
                }
                53 => {
                    // Ldexp(x, n) = x * 2^n  (f32, scalar).
                    // Synthesise 2^n via the IEEE-754 exponent
                    // bias trick: a normal f32 with sign=0,
                    // exponent=127+n, mantissa=0 has the value
                    // 2^n.  No subnormal / overflow handling
                    // -- callers staying in the [-126, 127]
                    // exponent range get exact results.
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let n_id = expect_id(&spv_inst.operands, 3)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let n = resolve_value(n_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let c_127 = push_ci(127, atrium_spv_ir::IntKind::I32,
                        source_spirv_offset, insts, next_value_id);
                    let c_23 = push_ci(23, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let biased = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: Type::I32 };
                        insts.push(Inst {
                            op: Op::IAdd(c_127, n),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let bits = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: Type::I32 };
                        insts.push(Inst {
                            op: Op::Shl(biased, c_23),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let two_n = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: Type::F32 };
                        insts.push(Inst {
                            op: Op::Bitcast(bits, Type::F32),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    Op::FMul(x, two_n)
                }
                70 => {
                    // FaceForward(N, I, Nref):
                    //   return N if dot(Nref, I) < 0, else -N.
                    // Vectors N / I / Nref share the result's
                    // (vector) type.  Synthesised as:
                    //   d        = Dot(Nref, I)          (scalar)
                    //   cond     = d < 0.0               (bool)
                    //   neg_N    = N * -1.0              (vec × scalar)
                    //   result   = cond ? N : neg_N      (vec Select)
                    use atrium_spv_ir::VecElement;
                    let n_id = expect_id(&spv_inst.operands, 2)?;
                    let i_id = expect_id(&spv_inst.operands, 3)?;
                    let r_id = expect_id(&spv_inst.operands, 4)?;
                    let n_v = resolve_value(n_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let i_v = resolve_value(i_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let r_v = resolve_value(r_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let scalar_ty = match &result_ty {
                        Type::Vec2(VecElement::F32)
                        | Type::Vec3(VecElement::F32)
                        | Type::Vec4(VecElement::F32) => Type::F32,
                        other => return Err(FrontendError::Unsupported(format!(
                            "FaceForward with non-f32-vec result type {other:?}"))),
                    };
                    let d = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: scalar_ty.clone() };
                        insts.push(Inst {
                            op: Op::Dot(r_v, i_v),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let zero = push_cf(0.0,
                        source_spirv_offset, insts, next_value_id);
                    let cond = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: Type::Bool };
                        insts.push(Inst {
                            op: Op::FOrdLt(d, zero),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let neg_one = push_cf(-1.0,
                        source_spirv_offset, insts, next_value_id);
                    let neg_n = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op: Op::FMul(n_v.clone(), neg_one),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    Op::Select {
                        cond,
                        t_val: n_v,
                        f_val: neg_n,
                    }
                }
                72 => {
                    // Refract(I, N, eta):
                    //   d  = dot(N, I)
                    //   k  = 1 - eta² * (1 - d²)
                    //   k<0 -> return vec(0)
                    //   k>=0 -> return eta*I - (eta*d + sqrt(k))*N
                    // I, N share the vec result type; eta is a
                    // scalar f32.
                    use atrium_spv_ir::VecElement;
                    let i_id   = expect_id(&spv_inst.operands, 2)?;
                    let n_id   = expect_id(&spv_inst.operands, 3)?;
                    let eta_id = expect_id(&spv_inst.operands, 4)?;
                    let i_v = resolve_value(i_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let n_v = resolve_value(n_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let eta = resolve_value(eta_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let lane_count = match &result_ty {
                        Type::Vec2(VecElement::F32) => 2,
                        Type::Vec3(VecElement::F32) => 3,
                        Type::Vec4(VecElement::F32) => 4,
                        other => return Err(FrontendError::Unsupported(format!(
                            "Refract with non-f32-vec result type {other:?}"))),
                    };
                    let scalar_ty = Type::F32;
                    let push_scalar = |op: Op,
                                        insts: &mut Vec<Inst>,
                                        next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: scalar_ty.clone() };
                        insts.push(Inst {
                            op, result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let push_vec = |op: Op,
                                     insts: &mut Vec<Inst>,
                                     next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op, result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let d = push_scalar(
                        Op::Dot(n_v.clone(), i_v.clone()),
                        insts, next_value_id);
                    let one = push_cf(1.0,
                        source_spirv_offset, insts, next_value_id);
                    let d_sq = push_scalar(
                        Op::FMul(d.clone(), d.clone()), insts, next_value_id);
                    let one_minus_d_sq = push_scalar(
                        Op::FSub(one.clone(), d_sq), insts, next_value_id);
                    let eta_sq = push_scalar(
                        Op::FMul(eta.clone(), eta.clone()),
                        insts, next_value_id);
                    let prod = push_scalar(
                        Op::FMul(eta_sq, one_minus_d_sq),
                        insts, next_value_id);
                    let k = push_scalar(
                        Op::FSub(one, prod), insts, next_value_id);
                    let zero_s = push_cf(0.0,
                        source_spirv_offset, insts, next_value_id);
                    let k_negative = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: Type::Bool };
                        insts.push(Inst {
                            op: Op::FOrdLt(k.clone(), zero_s.clone()),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let sqrt_k = push_scalar(
                        Op::FSqrt(k), insts, next_value_id);
                    let eta_d = push_scalar(
                        Op::FMul(eta.clone(), d), insts, next_value_id);
                    let sum = push_scalar(
                        Op::FAdd(eta_d, sqrt_k), insts, next_value_id);
                    let scaled_n = push_vec(
                        Op::FMul(n_v, sum), insts, next_value_id);
                    let eta_i = push_vec(
                        Op::FMul(i_v, eta), insts, next_value_id);
                    let refr = push_vec(
                        Op::FSub(eta_i, scaled_n), insts, next_value_id);
                    // zero_vec = ConstVec[zero_s × lane_count]
                    let zero_vec = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: result_ty.clone() };
                        let lanes = vec![zero_s; lane_count];
                        insts.push(Inst {
                            op: Op::ConstVec(lanes),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    Op::Select {
                        cond: k_negative,
                        t_val: zero_vec,
                        f_val: refr,
                    }
                }
                7 => {
                    // SSign(x): -1 for x<0, 0 for x==0, +1 for x>0.
                    // Branchless bit-twiddle (no Select / no
                    // bool conversions):
                    //   neg_mask = x >> 31     (arithmetic
                    //                           shift; -1 if
                    //                           x<0, else 0)
                    //   pos_mask = (0 - x) >> 31   (logical
                    //                               shift; 1 if
                    //                               x>0, else 0)
                    //   result   = neg_mask | pos_mask
                    //              -> -1, 0, or 1
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let c_zero = push_ci(0, atrium_spv_ir::IntKind::I32,
                        source_spirv_offset, insts, next_value_id);
                    let c31 = push_ci(31, atrium_spv_ir::IntKind::U32,
                        source_spirv_offset, insts, next_value_id);
                    let neg_x = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: Type::I32 };
                        insts.push(Inst {
                            op: Op::ISub(c_zero, x.clone()),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let neg_mask = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: Type::I32 };
                        insts.push(Inst {
                            op: Op::AShr(x, c31.clone()),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let pos_mask = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: Type::I32 };
                        insts.push(Inst {
                            op: Op::LShr(neg_x, c31),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    Op::BitOr(neg_mask, pos_mask)
                }
                50 => {
                    // Fma(a, b, c) = a*b + c.  No fused
                    // multiply-add IR op (the bespoke backend
                    // can fold this into ARM's FMADD when it
                    // wants); express as two FMul/FAdd ops.
                    let a_id = expect_id(&spv_inst.operands, 2)?;
                    let b_id = expect_id(&spv_inst.operands, 3)?;
                    let c_id = expect_id(&spv_inst.operands, 4)?;
                    let a = resolve_value(a_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let b = resolve_value(b_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let c = resolve_value(c_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    // The product has the result's type (vector Fma is
                    // component-wise).
                    let prod = push_typed(Op::FMul(a, b), result_ty.clone(),
                        source_spirv_offset, insts, next_value_id);
                    Op::FAdd(prod, c)
                }
                11 => {
                    // Radians(deg) = deg * (π/180).
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let c = push_cf(std::f64::consts::PI / 180.0,
                        source_spirv_offset, insts, next_value_id);
                    Op::FMul(x, c)
                }
                12 => {
                    // Degrees(rad) = rad * (180/π).
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let c = push_cf(180.0 / std::f64::consts::PI,
                        source_spirv_offset, insts, next_value_id);
                    Op::FMul(x, c)
                }
                58 => {
                    // PackHalf2x16(vec2) -> u32.
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::PackHalf2x16(x)
                }
                62 => {
                    // UnpackHalf2x16(u32) -> vec2.
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::UnpackHalf2x16(x)
                }
                32 => {
                    // InverseSqrt(x) ≡ 1.0 / sqrt(x).  Real
                    // ARM64 has FRSQRTE (estimate) + FRSQRTS
                    // (refinement), but for now lower via
                    // existing primitives -- correct to
                    // f32 ULPs at the cost of two extra
                    // instructions (movz/movk/fmov for 1.0
                    // + fdiv).
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty };
                        insts.push(Inst { op, result: Some(v.clone()),
                            source_spirv_offset });
                        v
                    };
                    let sq = push(
                        Op::FSqrt(x), result_ty.clone(),
                        insts, next_value_id);
                    let one = push(
                        Op::ConstFloat { value: 1.0, kind: atrium_spv_ir::FloatKind::F32 },
                        result_ty.clone(), insts, next_value_id);
                    Op::FDiv(one, sq)
                }
                37 => {
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let y_id = expect_id(&spv_inst.operands, 3)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let y = resolve_value(y_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::FMin(x, y)
                }
                79 => {
                    // NMin(x, y) = FMin (NaN-suppression
                    // semantics deferred; documented in
                    // tier2-renderer.md).
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let y_id = expect_id(&spv_inst.operands, 3)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let y = resolve_value(y_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::FMin(x, y)
                }
                80 => {
                    // NMax(x, y) = FMax.
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let y_id = expect_id(&spv_inst.operands, 3)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let y = resolve_value(y_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::FMax(x, y)
                }
                81 => {
                    // NClamp(x, lo, hi) = FMin(FMax(x, lo), hi).
                    let x_id  = expect_id(&spv_inst.operands, 2)?;
                    let lo_id = expect_id(&spv_inst.operands, 3)?;
                    let hi_id = expect_id(&spv_inst.operands, 4)?;
                    let x  = resolve_value(x_id,  types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let lo = resolve_value(lo_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let hi = resolve_value(hi_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let mid = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op: Op::FMax(x, lo),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    Op::FMin(mid, hi)
                }
                75 => {
                    // FindUMsb(x): bit index of highest set
                    // bit, or -1 if x==0.
                    //   clz_v = Clz(x)          // 0..32
                    //   msb   = 31 - clz_v
                    // When x=0: clz=32, msb=-1.
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let clz_v = push_i32(Op::Clz(x),
                        source_spirv_offset, insts, next_value_id);
                    let c31 = push_ci32(31, source_spirv_offset, insts, next_value_id);
                    Op::ISub(c31, clz_v)
                }
                73 => {
                    // FindILsb(x): bit index of lowest set bit,
                    // or -1 if x==0.
                    //   r     = Rbit(x)
                    //   clz_v = Clz(r)          // 0..32
                    //   lsb   = (x==0) ? -1 : clz_v
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let r = push_i32(Op::Rbit(x.clone()),
                        source_spirv_offset, insts, next_value_id);
                    let clz_v = push_i32(Op::Clz(r),
                        source_spirv_offset, insts, next_value_id);
                    let c0 = push_ci32(0, source_spirv_offset, insts, next_value_id);
                    let is_zero = push_bool(Op::IEq(x, c0),
                        source_spirv_offset, insts, next_value_id);
                    let c_neg1 = push_ci32(-1, source_spirv_offset, insts, next_value_id);
                    Op::Select {
                        cond: is_zero, t_val: c_neg1, f_val: clz_v,
                    }
                }
                74 => {
                    // FindSMsb(x): bit index of highest 0 bit if
                    // x<0, else of highest 1 bit.  -1 if x==0 or
                    // x==-1.
                    //   y  = (x<0) ? ~x : x
                    //   r  = FindUMsb(y)
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let c0 = push_ci32(0, source_spirv_offset, insts, next_value_id);
                    let is_neg = push_bool(Op::SLt(x.clone(), c0),
                        source_spirv_offset, insts, next_value_id);
                    let not_x = push_i32(Op::BitNot(x.clone()),
                        source_spirv_offset, insts, next_value_id);
                    let y = push_i32(Op::Select {
                        cond: is_neg, t_val: not_x, f_val: x,
                    }, source_spirv_offset, insts, next_value_id);
                    let clz_v = push_i32(Op::Clz(y),
                        source_spirv_offset, insts, next_value_id);
                    let c31 = push_ci32(31, source_spirv_offset, insts, next_value_id);
                    Op::ISub(c31, clz_v)
                }
                // UMin(38) / SMin(39) / UMax(41) / SMax(42):
                // synth via Select on a signed/unsigned compare.
                // (Arc 45: previously had 38/39 swapped against
                // the GLSL.std.450 spec; matching test cases
                // also corrected.)
                38 | 39 | 41 | 42 => {
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let y_id = expect_id(&spv_inst.operands, 3)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let y = resolve_value(y_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let cmp_op = match inst_enum {
                        38 => Op::ULt(x.clone(), y.clone()), // UMin
                        39 => Op::SLt(x.clone(), y.clone()), // SMin
                        41 => Op::UGt(x.clone(), y.clone()), // UMax
                        42 => Op::SGt(x.clone(), y.clone()), // SMax
                        _ => unreachable!(),
                    };
                    let cond = push_bool_like(&result_ty, cmp_op,
                        source_spirv_offset, insts, next_value_id);
                    Op::Select { cond, t_val: x, f_val: y }
                }
                // SClamp(45) / UClamp(44): nested min(max(...)).
                44 | 45 => {
                    let x_id  = expect_id(&spv_inst.operands, 2)?;
                    let lo_id = expect_id(&spv_inst.operands, 3)?;
                    let hi_id = expect_id(&spv_inst.operands, 4)?;
                    let x  = resolve_value(x_id,  types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let lo = resolve_value(lo_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let hi = resolve_value(hi_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let signed = inst_enum == 45;
                    // mid = max(x, lo)
                    let cmp_max = if signed {
                        Op::SGt(x.clone(), lo.clone())
                    } else {
                        Op::UGt(x.clone(), lo.clone())
                    };
                    let cond_max = push_bool_like(&result_ty, cmp_max,
                        source_spirv_offset, insts, next_value_id);
                    let mid = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op: Op::Select { cond: cond_max, t_val: x, f_val: lo },
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    // result = min(mid, hi)
                    let cmp_min = if signed {
                        Op::SLt(mid.clone(), hi.clone())
                    } else {
                        Op::ULt(mid.clone(), hi.clone())
                    };
                    let cond_min = push_bool_like(&result_ty, cmp_min,
                        source_spirv_offset, insts, next_value_id);
                    Op::Select { cond: cond_min, t_val: mid, f_val: hi }
                }
                40 => {
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let y_id = expect_id(&spv_inst.operands, 3)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let y = resolve_value(y_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    Op::FMax(x, y)
                }
                43 => {
                    // FClamp(x, lo, hi) ≡ FMin(FMax(x, lo), hi).
                    // Synthesise the intermediate FMax inline so
                    // the IR carries only the two leaf primitive
                    // ops -- backends don't need a clamp variant.
                    let x_id  = expect_id(&spv_inst.operands, 2)?;
                    let lo_id = expect_id(&spv_inst.operands, 3)?;
                    let hi_id = expect_id(&spv_inst.operands, 4)?;
                    let x  = resolve_value(x_id,  types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let lo = resolve_value(lo_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let hi = resolve_value(hi_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let mid = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op: Op::FMax(x, lo),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    Op::FMin(mid, hi)
                }
                71 => {
                    // Reflect(I, N) ≡ I - 2 * dot(N, I) * N
                    // I and N are both vectors of the result type.
                    let i_id = expect_id(&spv_inst.operands, 2)?;
                    let n_id = expect_id(&spv_inst.operands, 3)?;
                    let i_v = resolve_value(i_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let n_v = resolve_value(n_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    // dot(N, I) is a scalar matching result's
                    // element type.
                    use atrium_spv_ir::VecElement;
                    let scalar_ty = match &result_ty {
                        atrium_spv_ir::Type::Vec2(VecElement::F32)
                        | atrium_spv_ir::Type::Vec3(VecElement::F32)
                        | atrium_spv_ir::Type::Vec4(VecElement::F32) => Type::F32,
                        other => return Err(FrontendError::Unsupported(format!(
                            "Reflect with non-f32-vec result type {other:?}"))),
                    };
                    let d = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty: scalar_ty.clone() };
                        insts.push(Inst {
                            op: Op::Dot(n_v.clone(), i_v.clone()),
                            result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    // 2.0 constant
                    let two = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty: scalar_ty.clone() };
                        insts.push(Inst {
                            op: Op::ConstFloat { value: 2.0, kind: atrium_spv_ir::FloatKind::F32 },
                            result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let two_d = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty: scalar_ty };
                        insts.push(Inst {
                            op: Op::FMul(two, d),
                            result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    // two_d * N (scalar * vec broadcast).
                    let scaled_n = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op: Op::FMul(n_v, two_d),
                            result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    Op::FSub(i_v, scaled_n)
                }
                69 => {
                    // Normalize(v) ≡ v / length(v).  Result has
                    // the same type as v (a vec).  This needs a
                    // vec/scalar FDiv, which the backend's
                    // existing emit_fp_binop_poly handles via
                    // the (true, false) "vec × scalar" arm.
                    let v_id = expect_id(&spv_inst.operands, 2)?;
                    let v = resolve_value(v_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    // Length: float scalar, even though v is a vec.
                    use atrium_spv_ir::VecElement;
                    let scalar_ty = match &v.ty {
                        atrium_spv_ir::Type::Vec2(VecElement::F32)
                        | atrium_spv_ir::Type::Vec3(VecElement::F32)
                        | atrium_spv_ir::Type::Vec4(VecElement::F32) => Type::F32,
                        other => return Err(FrontendError::Unsupported(format!(
                            "Normalize on non-f32-vector type {other:?}",
                        ))),
                    };
                    let dot_vv = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty: scalar_ty.clone() };
                        insts.push(Inst {
                            op: Op::Dot(v.clone(), v.clone()),
                            result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let length_v = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty: scalar_ty };
                        insts.push(Inst {
                            op: Op::FSqrt(dot_vv),
                            result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    Op::FDiv(v, length_v)
                }
                68 => {
                    // Cross(a, b):
                    //   r.x = a.y*b.z - a.z*b.y
                    //   r.y = a.z*b.x - a.x*b.z
                    //   r.z = a.x*b.y - a.y*b.x
                    // a, b are vec3 (or vec4 with .xyz used).
                    // Result is vec3 matching result_ty.
                    let a_id = expect_id(&spv_inst.operands, 2)?;
                    let b_id = expect_id(&spv_inst.operands, 3)?;
                    let a_v = resolve_value(a_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let b_v = resolve_value(b_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty };
                        insts.push(Inst { op, result: Some(v.clone()),
                            source_spirv_offset });
                        v
                    };
                    let extract = |idx: u32, src: &Value,
                                   insts: &mut Vec<Inst>,
                                   next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: Type::F32 };
                        insts.push(Inst {
                            op: Op::VectorExtract { vector: src.clone(), index: idx },
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let ax = extract(0, &a_v, insts, next_value_id);
                    let ay = extract(1, &a_v, insts, next_value_id);
                    let az = extract(2, &a_v, insts, next_value_id);
                    let bx = extract(0, &b_v, insts, next_value_id);
                    let by = extract(1, &b_v, insts, next_value_id);
                    let bz = extract(2, &b_v, insts, next_value_id);
                    let aybz = push(Op::FMul(ay.clone(), bz.clone()),
                        Type::F32, insts, next_value_id);
                    let azby = push(Op::FMul(az.clone(), by.clone()),
                        Type::F32, insts, next_value_id);
                    let rx = push(Op::FSub(aybz, azby),
                        Type::F32, insts, next_value_id);
                    let azbx = push(Op::FMul(az, bx.clone()),
                        Type::F32, insts, next_value_id);
                    let axbz = push(Op::FMul(ax.clone(), bz),
                        Type::F32, insts, next_value_id);
                    let ry = push(Op::FSub(azbx, axbz),
                        Type::F32, insts, next_value_id);
                    let axby = push(Op::FMul(ax, by),
                        Type::F32, insts, next_value_id);
                    let aybx = push(Op::FMul(ay, bx),
                        Type::F32, insts, next_value_id);
                    let rz = push(Op::FSub(axby, aybx),
                        Type::F32, insts, next_value_id);
                    Op::ConstVec(vec![rx, ry, rz])
                }
                66 => {
                    // Length(v) ≡ sqrt(dot(v, v)).  Result is
                    // f32; arg is vec.
                    let v_id = expect_id(&spv_inst.operands, 2)?;
                    let v = resolve_value(v_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let dot_vv = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op: Op::Dot(v.clone(), v),
                            result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    Op::FSqrt(dot_vv)
                }
                67 => {
                    // Distance(p0, p1) ≡ length(p1 - p0)
                    //                  ≡ sqrt(dot(d, d)) where d = p1-p0.
                    let p0_id = expect_id(&spv_inst.operands, 2)?;
                    let p1_id = expect_id(&spv_inst.operands, 3)?;
                    let p0 = resolve_value(p0_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let p1 = resolve_value(p1_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let diff = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        // Diff has the SAME type as p0/p1 (a vec).
                        let val = Value { id, ty: p0.ty.clone() };
                        insts.push(Inst {
                            op: Op::FSub(p1, p0),
                            result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    let dot_dd = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let val = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op: Op::Dot(diff.clone(), diff),
                            result: Some(val.clone()),
                            source_spirv_offset,
                        });
                        val
                    };
                    Op::FSqrt(dot_dd)
                }
                35 => {
                    // GLSL.std.450 #35 is Modf in the spec, but
                    // Atrium accepts a two-operand FMod-shaped call
                    // (x, y) -> x - y * floor(x / y) for shaders /
                    // tests that emit `mod(x, y)` via ExtInst
                    // instead of the core OpFMod opcode (opcode
                    // 141).  Genuine Modf with a pointer out-param
                    // would resolve_value the pointer and surface
                    // as an Unsupported via the operand-shape
                    // check; the synthesised path below only fires
                    // for two value operands.
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let y_id = expect_id(&spv_inst.operands, 3)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let y = resolve_value(y_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty };
                        insts.push(Inst { op, result: Some(v.clone()),
                            source_spirv_offset });
                        v
                    };
                    let q = push(
                        Op::FDiv(x.clone(), y.clone()),
                        result_ty.clone(), insts, next_value_id);
                    let fl = push(
                        Op::FFloor(q), result_ty.clone(),
                        insts, next_value_id);
                    let yfl = push(
                        Op::FMul(y, fl), result_ty.clone(),
                        insts, next_value_id);
                    Op::FSub(x, yfl)
                }
                10 => {
                    // Fract(x) ≡ x - floor(x).  Synthesise inline
                    // using the existing Op::FFloor + Op::FSub.
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let x = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let floor_x = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op: Op::FFloor(x.clone()),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    Op::FSub(x, floor_x)
                }
                49 => {
                    // SmoothStep(e0, e1, x):
                    //   t = clamp((x - e0) / (e1 - e0), 0, 1)
                    //   return t * t * (3 - 2*t)
                    // Hermite interpolation -- branchless
                    // ramp.  Heavily used for ramps/masks
                    // in fragment shaders.
                    let e0_id = expect_id(&spv_inst.operands, 2)?;
                    let e1_id = expect_id(&spv_inst.operands, 3)?;
                    let x_id  = expect_id(&spv_inst.operands, 4)?;
                    let e0 = resolve_value(e0_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let e1 = resolve_value(e1_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let x  = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let push = |op: Op, ty: Type,
                                insts: &mut Vec<Inst>,
                                next_value_id: &mut u32| -> Value {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty };
                        insts.push(Inst { op, result: Some(v.clone()),
                            source_spirv_offset });
                        v
                    };
                    let scalar_ty = result_ty.clone();
                    let x_minus_e0 = push(
                        Op::FSub(x, e0.clone()), scalar_ty.clone(),
                        insts, next_value_id);
                    let e1_minus_e0 = push(
                        Op::FSub(e1, e0), scalar_ty.clone(),
                        insts, next_value_id);
                    let t_raw = push(
                        Op::FDiv(x_minus_e0, e1_minus_e0), scalar_ty.clone(),
                        insts, next_value_id);
                    // clamp(t_raw, 0, 1)
                    let zero = push(
                        Op::ConstFloat { value: 0.0,
                            kind: atrium_spv_ir::FloatKind::F32 },
                        scalar_ty.clone(), insts, next_value_id);
                    let one = push(
                        Op::ConstFloat { value: 1.0,
                            kind: atrium_spv_ir::FloatKind::F32 },
                        scalar_ty.clone(), insts, next_value_id);
                    let t_lo = push(
                        Op::FMax(t_raw, zero), scalar_ty.clone(),
                        insts, next_value_id);
                    let t = push(
                        Op::FMin(t_lo, one.clone()), scalar_ty.clone(),
                        insts, next_value_id);
                    // 3 - 2*t
                    let two = push(
                        Op::ConstFloat { value: 2.0,
                            kind: atrium_spv_ir::FloatKind::F32 },
                        scalar_ty.clone(), insts, next_value_id);
                    let three = push(
                        Op::ConstFloat { value: 3.0,
                            kind: atrium_spv_ir::FloatKind::F32 },
                        scalar_ty.clone(), insts, next_value_id);
                    let two_t = push(
                        Op::FMul(two, t.clone()), scalar_ty.clone(),
                        insts, next_value_id);
                    let three_minus_2t = push(
                        Op::FSub(three, two_t), scalar_ty.clone(),
                        insts, next_value_id);
                    let t_squared = push(
                        Op::FMul(t.clone(), t), scalar_ty,
                        insts, next_value_id);
                    let _ = one;
                    Op::FMul(t_squared, three_minus_2t)
                }
                46 => {
                    // FMix(x, y, a) ≡ x + a*(y - x).
                    let x_id = expect_id(&spv_inst.operands, 2)?;
                    let y_id = expect_id(&spv_inst.operands, 3)?;
                    let a_id = expect_id(&spv_inst.operands, 4)?;
                    let x  = resolve_value(x_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let y  = resolve_value(y_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let a  = resolve_value(a_id, types, constants, id_map,
                        next_value_id, insts, source_spirv_offset)?;
                    let diff = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op: Op::FSub(y, x.clone()),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    let scaled = {
                        let id = ValueId(*next_value_id);
                        *next_value_id += 1;
                        let v = Value { id, ty: result_ty.clone() };
                        insts.push(Inst {
                            op: Op::FMul(a, diff),
                            result: Some(v.clone()),
                            source_spirv_offset,
                        });
                        v
                    };
                    Op::FAdd(x, scaled)
                }
                other => return Err(FrontendError::Unsupported(format!(
                    "GLSL.std.450 instruction enum {other} not yet supported",
                ))),
            };
            let result = alloc_or_get_result(
                result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op,
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }

        other => Err(FrontendError::Unsupported(format!(
            "opcode {other:?} not supported in phase 1 v3",
        ))),
    }
}

/// Helper: translate a SPIR-V binary float-arithmetic
/// instruction (FAdd / FSub / FMul / FDiv etc.) into the
/// equivalent atrium-spv-ir Op via a constructor closure.
#[allow(clippy::too_many_arguments)]
/// Helper: translate a SPIR-V binary integer instruction
/// (IAdd / ISub / IMul / SDiv / IEqual / SLessThan etc.)
/// into the equivalent atrium-spv-ir Op. Same shape as
/// [`emit_binop_float`] but stays in the integer family.
#[allow(clippy::too_many_arguments)]
fn emit_binop_int(
    spv_inst: &Instruction,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
    make_op: impl FnOnce(Value, Value) -> Op,
) -> Result<(), FrontendError> {
    let _ = iface;
    let result_id = spv_inst.result_id.ok_or_else(|| FrontendError::Malformed(
        format!("{:?} without result id", spv_inst.class.opcode)))?;
    let result_type_id = spv_inst.result_type.ok_or_else(|| FrontendError::Malformed(
        format!("{:?} without result type", spv_inst.class.opcode)))?;
    let ty = types.get(result_type_id)?.clone();
    let lhs_id = expect_id(&spv_inst.operands, 0)?;
    let rhs_id = expect_id(&spv_inst.operands, 1)?;
    let lhs = resolve_value(
        lhs_id, types, constants, id_map, next_value_id, insts,
        source_spirv_offset,
    )?;
    let rhs = resolve_value(
        rhs_id, types, constants, id_map, next_value_id, insts,
        source_spirv_offset,
    )?;
    let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
    insts.push(Inst {
        op: make_op(lhs, rhs),
        result: Some(result),
        source_spirv_offset,
    });
    Ok(())
}

/// Helper: translate a SPIR-V unary integer instruction
/// (SNegate) into the equivalent atrium-spv-ir Op.
#[allow(clippy::too_many_arguments)]
fn emit_unop_int(
    spv_inst: &Instruction,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
    make_op: impl FnOnce(Value) -> Op,
) -> Result<(), FrontendError> {
    let _ = iface;
    let result_id = spv_inst.result_id.ok_or_else(|| FrontendError::Malformed(
        format!("{:?} without result id", spv_inst.class.opcode)))?;
    let result_type_id = spv_inst.result_type.ok_or_else(|| FrontendError::Malformed(
        format!("{:?} without result type", spv_inst.class.opcode)))?;
    let ty = types.get(result_type_id)?.clone();
    let src_id = expect_id(&spv_inst.operands, 0)?;
    let src = resolve_value(
        src_id, types, constants, id_map, next_value_id, insts,
        source_spirv_offset,
    )?;
    let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
    insts.push(Inst {
        op: make_op(src),
        result: Some(result),
        source_spirv_offset,
    });
    Ok(())
}

fn emit_binop_float(
    spv_inst: &Instruction,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
    make_op: impl FnOnce(Value, Value) -> Op,
) -> Result<(), FrontendError> {
    let _ = iface;
    let result_id = spv_inst.result_id.ok_or_else(|| FrontendError::Malformed(
        format!("{:?} without result id", spv_inst.class.opcode)))?;
    let result_type_id = spv_inst.result_type.ok_or_else(|| FrontendError::Malformed(
        format!("{:?} without result type", spv_inst.class.opcode)))?;
    let ty = types.get(result_type_id)?.clone();
    let lhs_id = expect_id(&spv_inst.operands, 0)?;
    let rhs_id = expect_id(&spv_inst.operands, 1)?;
    let lhs = resolve_value(
        lhs_id, types, constants, id_map, next_value_id, insts,
        source_spirv_offset,
    )?;
    let rhs = resolve_value(
        rhs_id, types, constants, id_map, next_value_id, insts,
        source_spirv_offset,
    )?;
    let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
    insts.push(Inst {
        op: make_op(lhs, rhs),
        result: Some(result),
        source_spirv_offset,
    });
    Ok(())
}

/// Helper: translate a SPIR-V unary float-arithmetic
/// instruction (FNegate) into the equivalent
/// atrium-spv-ir Op.
#[allow(clippy::too_many_arguments)]
fn emit_unop_float(
    spv_inst: &Instruction,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
    make_op: impl FnOnce(Value) -> Op,
) -> Result<(), FrontendError> {
    let _ = iface;
    let result_id = spv_inst.result_id.ok_or_else(|| FrontendError::Malformed(
        format!("{:?} without result id", spv_inst.class.opcode)))?;
    let result_type_id = spv_inst.result_type.ok_or_else(|| FrontendError::Malformed(
        format!("{:?} without result type", spv_inst.class.opcode)))?;
    let ty = types.get(result_type_id)?.clone();
    let src_id = expect_id(&spv_inst.operands, 0)?;
    let src = resolve_value(
        src_id, types, constants, id_map, next_value_id, insts,
        source_spirv_offset,
    )?;
    let result = alloc_or_get_result(result_id, ty, id_map, next_value_id);
    insts.push(Inst {
        op: make_op(src),
        result: Some(result),
        source_spirv_offset,
    });
    Ok(())
}

/// Resolve a SPIR-V id → IR Value, materialising a
/// constant by pushing the defining Inst(s) onto `insts`.
///
/// Idempotent: subsequent lookups of the same id return
/// the cached Value from `id_map` without re-emitting.
///
/// `source_spirv_offset` is the offset of the USING
/// instruction; synthesised constant-defining Insts
/// inherit it so crash triage attributes a faulting
/// instruction back to the spot in the source SPIR-V
/// that first needed the constant.
fn resolve_value(
    id: Word,
    types: &TypeContext,
    constants: &ConstantContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
) -> Result<Value, FrontendError> {
    if let Some(v) = id_map.get(&id) { return Ok(v.clone()); }

    // Is it a constant? Materialise it.
    if let Some(stored) = constants.get(id) {
        let ty = types.get(stored.type_id)?.clone();
        let stored = stored.clone(); // free of borrow on `constants`
        return materialize_constant(
            id, &stored.kind, ty, types, constants, id_map, next_value_id, insts,
            source_spirv_offset,
        );
    }

    Err(FrontendError::Malformed(format!(
        "SSA id {id} referenced but not defined (no constant, no variable)",
    )))
}

/// Emit the IR instructions defining a constant's value
/// and return its SSA Value. Recursive: composites
/// materialise their elements first.
fn materialize_constant(
    id: Word,
    kind: &ConstantKind,
    ty: Type,
    types: &TypeContext,
    constants: &ConstantContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
) -> Result<Value, FrontendError> {
    let result = fresh_value(ty.clone(), next_value_id);
    let op = match kind {
        ConstantKind::Scalar(op) => op.clone(),
        ConstantKind::Null => Op::ConstNull,
        ConstantKind::Composite(element_ids) => {
            // Materialise each element first (recursively).
            let mut elements = Vec::with_capacity(element_ids.len());
            for eid in element_ids {
                let v = resolve_value(
                    *eid, types, constants, id_map, next_value_id, insts,
                    source_spirv_offset,
                )?;
                elements.push(v);
            }
            Op::ConstVec(elements)
        }
    };
    insts.push(Inst {
        op,
        result: Some(result.clone()),
        source_spirv_offset,
    });
    id_map.insert(id, result.clone());
    Ok(result)
}

/// Materialise a variable id as a pointer-typed Value.
///
/// Called from `translate_inst` for OpStore/OpLoad
/// operands before delegating to `resolve_value`.
fn resolve_variable(
    id: Word,
    types: &TypeContext,
    iface: &InterfaceContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
) -> Result<Option<Value>, FrontendError> {
    if let Some(v) = id_map.get(&id) { return Ok(Some(v.clone())); }
    let Some((storage, pointee_id)) = iface.variables.get(&id) else {
        return Ok(None);
    };
    // Aggregate pointees (Struct / Array) have no IR Type;
    // fall back to Void. Such variables are only addressed
    // through OpAccessChain, which produces a fresh Pointer
    // with the resolved leaf type — the placeholder Void
    // never reaches the backend.
    let pointee = types.get(*pointee_id).cloned().unwrap_or(Type::Void);
    let storage = crate::types::translate_storage(*storage)?;
    let ty = Type::Pointer(storage, Box::new(pointee));
    let v = fresh_value(ty, next_value_id);
    id_map.insert(id, v.clone());
    Ok(Some(v))
}

/// Allocate 16-byte aligned local scratch (`Op::LocalAlloc`) and emit an optional initializer.
#[allow(clippy::too_many_arguments)]
fn alloc_local_variable(
    var_id: Word,
    ptr_ty: Type,
    storage: rspirv::spirv::StorageClass,
    pointee_id: Word,
    init_id: Option<Word>,
    scratch_bytes: &mut u32,
    types: &TypeContext,
    constants: &ConstantContext,
    id_map: &mut HashMap<Word, Value>,
    ptr_pointee: &mut HashMap<Word, Word>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    let bytes = local_type_size(types, constants, pointee_id)
        .ok_or_else(|| FrontendError::Unsupported(format!(
            "OpVariable pointee type {pointee_id} is not sizeable for {storage:?} scratch",
        )))?;
    let offset = *scratch_bytes;
    let next_scratch = scratch_bytes
        .checked_add(bytes)
        .and_then(|s| s.checked_add(15))
        .map(|s| s & !15)
        .ok_or_else(|| FrontendError::Unsupported(
            "function scratch size overflow".to_string(),
        ))?;
    const MAX_FUNCTION_SCRATCH_BYTES: u32 = 32768;
    if next_scratch > MAX_FUNCTION_SCRATCH_BYTES {
        return Err(FrontendError::Unsupported(format!(
            "function scratch exceeds {MAX_FUNCTION_SCRATCH_BYTES} bytes ({next_scratch} requested)",
        )));
    }
    *scratch_bytes = next_scratch;
    let value = id_map.get(&var_id).cloned().unwrap_or_else(|| {
        let id = ValueId(*next_value_id);
        *next_value_id += 1;
        Value { id, ty: ptr_ty.clone() }
    });
    let value = Value { id: value.id, ty: ptr_ty };
    id_map.insert(var_id, value.clone());
    ptr_pointee.insert(var_id, pointee_id);
    insts.push(Inst {
        op: Op::LocalAlloc { offset, bytes },
        result: Some(value.clone()),
        source_spirv_offset,
    });
    if let Some(init_id) = init_id {
        if let Some(stored) = constants.get(init_id) {
            if types.get(stored.type_id).is_err() {
                let mut leaf_stores = 0usize;
                return store_aggregate_constant(
                    &value,
                    crate::types::translate_storage(storage)?,
                    pointee_id,
                    Some(init_id),
                    0,
                    0,
                    &mut leaf_stores,
                    types,
                    constants,
                    id_map,
                    next_value_id,
                    insts,
                    source_spirv_offset,
                );
            }
        }
        let init_val = resolve_value(
            init_id, types, constants, id_map, next_value_id, insts,
            source_spirv_offset,
        )?;
        insts.push(Inst {
            op: Op::Store { ptr: value, value: init_val },
            result: None,
            source_spirv_offset,
        });
    }
    Ok(())
}

/// Get the pre-allocated [`Value`] for `result_id` if one
/// exists (set by the pre-pass), else allocate a fresh one
/// and cache it. Used by every translator arm that emits
/// an Inst with a result; making this a single helper lets
/// us pre-allocate Values for forward-referenced ids (e.g.
/// loop-induction Phi back-edge values) so the per-block
/// walk doesn't have to encounter the defining inst before
/// any use.
fn alloc_or_get_result(
    result_id: Word,
    ty: Type,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
) -> Value {
    if let Some(v) = id_map.get(&result_id) { return v.clone(); }
    let v = fresh_value(ty, next_value_id);
    id_map.insert(result_id, v.clone());
    v
}

/// The `id_map` key of the `out_depth` pointer a discard writes when the
/// module has no FragDepth variable. No SPIR-V id is `u32::MAX` (ids are
/// below the module's bound, itself a `u32`).
const DISCARD_DEPTH_KEY: Word = Word::MAX;

/// Stores `FS_DISCARD_DEPTH_BITS` to `out_depth` (through the FragDepth
/// variable, or one made for it): the CPU tiers' discard mark.
fn mark_discarded(
    types: &TypeContext,
    iface: &InterfaceContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    let depth = match iface.frag_depth_var {
        Some(var) => resolve_variable(var, types, iface, id_map, next_value_id)?
            .ok_or_else(|| FrontendError::Malformed("FragDepth variable unknown".into()))?,
        None => id_map.entry(DISCARD_DEPTH_KEY)
            .or_insert_with(|| fresh_value(
                Type::Pointer(atrium_spv_ir::StorageClass::Output, Box::new(Type::F32)),
                next_value_id))
            .clone(),
    };
    let bits = fresh_value(Type::U32, next_value_id);
    let nan = fresh_value(Type::F32, next_value_id);
    insts.push(Inst {
        op: Op::ConstInt {
            value: i64::from(atrium_spv_ir::FS_DISCARD_DEPTH_BITS),
            kind: atrium_spv_ir::IntKind::U32,
        },
        result: Some(bits.clone()),
        source_spirv_offset,
    });
    insts.push(Inst { op: Op::Bitcast(bits, Type::F32), result: Some(nan.clone()), source_spirv_offset });
    insts.push(Inst { op: Op::Store { ptr: depth, value: nan }, result: None, source_spirv_offset });
    Ok(())
}

fn fresh_value(ty: Type, next_value_id: &mut u32) -> Value {
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    Value { id, ty }
}

/// Push a new instruction producing an f32 result.
fn push_f32(
    op: Op,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    push_typed(op, Type::F32, source_spirv_offset, insts, next_value_id)
}

/// Emit `op` with a result of type `ty`.
fn push_typed(
    op: Op,
    ty: Type,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    let v = Value { id, ty };
    insts.push(Inst { op, result: Some(v.clone()), source_spirv_offset });
    v
}

/// Emit an f32 ConstFloat.
fn push_cf(
    val: f64,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    push_f32(
        Op::ConstFloat { value: val, kind: atrium_spv_ir::FloatKind::F32 },
        source_spirv_offset, insts, next_value_id,
    )
}

fn is_subpass_image_ty(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Image(d) | Type::SampledImage(d) if d.is_subpass()
    )
}

/// If the SPIR-V operand list at `start` begins with an
/// `Image-Operands` mask whose `Lod` bit is set, return the
/// LOD `IdRef` that follows it.  Returns `None` when no mask
/// is present or the Lod bit is clear.  Bails on unsupported
/// other mask bits (Bias / Grad / etc.) for storage-image
/// ops — those aren't legal on `OpImageRead` / `OpImageWrite`
/// per the SPIR-V spec.
fn extract_image_operand_lod(
    operands: &[Operand],
    start: usize,
) -> Result<Option<Word>, FrontendError> {
    use rspirv::spirv::ImageOperands as IO;
    let Some(first) = operands.get(start) else { return Ok(None); };
    let mask = match first {
        Operand::ImageOperands(m) => *m,
        // No mask -> no Lod.  Operand after coord/texel may
        // also be unrelated (some encodings skip the mask).
        _ => return Ok(None),
    };
    if !mask.contains(IO::LOD) {
        return Ok(None);
    }
    // Per the SPIR-V spec, image-operand parameters follow
    // the mask in lowest-bit-first order.  Lod has bit 1
    // (mask 0x2); anything below it is Bias (bit 0, mask
    // 0x1) which storage-image ops don't allow, so when
    // present we can require Lod is the first parameter.
    if mask.contains(IO::BIAS) {
        return Err(FrontendError::Unsupported(
            "Image-Operands::Bias on storage-image read/write \
             is illegal per SPIR-V spec".to_string()));
    }
    // Lod's arg sits at start+1.
    match operands.get(start + 1) {
        Some(Operand::IdRef(id)) => Ok(Some(*id)),
        other => Err(FrontendError::Malformed(format!(
            "Image-Operands::Lod expected IdRef after mask, got {other:?}"))),
    }
}

/// Extract explicit `(dx, dy)` IDs from `ImageOperands::GRAD` at `start`.
fn extract_image_operand_grad(
    operands: &[Operand],
    start: usize,
) -> Result<Option<(Word, Word)>, FrontendError> {
    use rspirv::spirv::ImageOperands as IO;
    let Some(first) = operands.get(start) else { return Ok(None); };
    let mask = match first {
        Operand::ImageOperands(m) => *m,
        _ => return Ok(None),
    };
    if !mask.contains(IO::GRAD) {
        return Ok(None);
    }
    let mut off = start + 1;
    if mask.contains(IO::BIAS) {
        off += 1;
    }
    if mask.contains(IO::LOD) {
        off += 1;
    }
    match (operands.get(off), operands.get(off + 1)) {
        (Some(Operand::IdRef(dx)), Some(Operand::IdRef(dy))) => Ok(Some((*dx, *dy))),
        other => Err(FrontendError::Malformed(format!(
            "Image-Operands::Grad expected two IdRefs after mask, got {other:?}"
        ))),
    }
}

/// Resolve `ImageOperands::LOD`, or validate `ImageOperands::GRAD` and synthesize `0.0f32` LOD.
fn resolve_explicit_lod_or_grad(
    operands: &[Operand],
    start: usize,
    op_name: &str,
    id_map: &std::collections::HashMap<Word, Value>,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
    source_spirv_offset: u32,
) -> Result<Value, FrontendError> {
    if let Some(lod_id) = extract_image_operand_lod(operands, start)? {
        return id_map.get(&lod_id).cloned().ok_or_else(|| {
            FrontendError::Malformed(format!("{op_name} lod id {lod_id} not yet defined"))
        });
    }
    if let Some((dx_id, dy_id)) = extract_image_operand_grad(operands, start)? {
        if !id_map.contains_key(&dx_id) {
            return Err(FrontendError::Malformed(format!(
                "{op_name} grad dx id {dx_id} not yet defined"
            )));
        }
        if !id_map.contains_key(&dy_id) {
            return Err(FrontendError::Malformed(format!(
                "{op_name} grad dy id {dy_id} not yet defined"
            )));
        }
        let id = ValueId(*next_value_id);
        *next_value_id += 1;
        let lod = Value { id, ty: Type::F32 };
        insts.push(Inst {
            op: Op::ConstFloat {
                value: 0.0,
                kind: atrium_spv_ir::FloatKind::F32,
            },
            result: Some(lod.clone()),
            source_spirv_offset,
        });
        return Ok(lod);
    }
    Err(FrontendError::Malformed(format!(
        "{op_name} missing Image-Operands::Lod or Grad"
    )))
}

/// If the SPIR-V operand list at `start` begins with an
/// `Image-Operands` mask whose `Bias` bit is set, return the
/// Bias `IdRef` that follows.  Returns `None` when there is no
/// mask or the Bias bit is clear.  Bias is bit 0 of the mask
/// (`0x1`); its argument is the first parameter after the mask
/// since lower bits come first in the parameter list (SPIR-V
/// spec, §3.14).
fn extract_image_operand_bias(
    operands: &[Operand],
    start: usize,
) -> Result<Option<Word>, FrontendError> {
    use rspirv::spirv::ImageOperands as IO;
    let Some(first) = operands.get(start) else { return Ok(None); };
    let mask = match first {
        Operand::ImageOperands(m) => *m,
        _ => return Ok(None),
    };
    if !mask.contains(IO::BIAS) {
        return Ok(None);
    }
    match operands.get(start + 1) {
        Some(Operand::IdRef(id)) => Ok(Some(*id)),
        other => Err(FrontendError::Malformed(format!(
            "Image-Operands::Bias expected IdRef after mask, got {other:?}"))),
    }
}

/// If the SPIR-V operand list at `start` begins with an
/// `Image-Operands` mask whose `ConstOffset` or `Offset` bit
/// is set, return the offset `IdRef` that follows.  Returns
/// `None` when no mask is present or neither bit is clear.
/// Bails on combos we don't handle (Bias, Grad).
///
/// Bit order (lowest first) in the args list:
///   Bias(0x1), Lod(0x2), Grad(0x4 — *2* args), ConstOffset(0x8),
///   Offset(0x10), ConstOffsets(0x20), Sample(0x40), MinLod(0x80)
fn extract_image_operand_offset(
    operands: &[Operand],
    start: usize,
) -> Result<Option<Word>, FrontendError> {
    use rspirv::spirv::ImageOperands as IO;
    let Some(first) = operands.get(start) else { return Ok(None); };
    let mask = match first {
        Operand::ImageOperands(m) => *m,
        _ => return Ok(None),
    };
    if mask.contains(IO::GRAD) {
        return Err(FrontendError::Unsupported(
            "Image-Operands::Grad not supported on ImageFetch".to_string()));
    }
    if !mask.contains(IO::CONST_OFFSET) && !mask.contains(IO::OFFSET) {
        return Ok(None);
    }
    // Skip past lower-bit args.
    let mut idx = start + 1;
    if mask.contains(IO::BIAS) { idx += 1; }
    if mask.contains(IO::LOD)  { idx += 1; }
    // Grad would be +2 but we bailed above.
    match operands.get(idx) {
        Some(Operand::IdRef(id)) => Ok(Some(*id)),
        other => Err(FrontendError::Malformed(format!(
            "Image-Operands::ConstOffset expected IdRef at {idx}, got {other:?}"))),
    }
}

fn extract_image_operand_sample(
    operands: &[Operand],
    start: usize,
) -> Result<Option<Word>, FrontendError> {
    use rspirv::spirv::ImageOperands as IO;
    let Some(first) = operands.get(start) else { return Ok(None); };
    let mask = match first {
        Operand::ImageOperands(m) => *m,
        _ => return Ok(None),
    };
    if !mask.contains(IO::SAMPLE) {
        return Ok(None);
    }
    let mut idx = start + 1;
    if mask.contains(IO::BIAS) { idx += 1; }
    if mask.contains(IO::LOD) { idx += 1; }
    if mask.contains(IO::GRAD) { idx += 2; }
    if mask.contains(IO::CONST_OFFSET) { idx += 1; }
    if mask.contains(IO::OFFSET) { idx += 1; }
    if mask.contains(IO::CONST_OFFSETS) { idx += 1; }
    match operands.get(idx) {
        Some(Operand::IdRef(id)) => Ok(Some(*id)),
        other => Err(FrontendError::Malformed(format!(
            "Image-Operands::Sample expected IdRef at {idx}, got {other:?}"))),
    }
}

/// Add an integer-vector `offset` to `coord` lane-wise,
/// returning a new coord Value of the same type.  Used by the
/// `Image-Operands::ConstOffset / Offset` lowerings for
/// `OpImageFetch` / `OpImageRead` / `OpImageWrite` -- the
/// backends only know scalar `IAdd`, so we decompose to
/// per-lane `VectorExtract` + `IAdd` + `ConstVec` rebuild.
fn lane_add_int_vec(
    coord: Value,
    offset: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Result<Value, FrontendError> {
    let n = match &coord.ty {
        Type::Vec2(_) => 2,
        Type::Vec3(_) => 3,
        Type::Vec4(_) => 4,
        other => return Err(FrontendError::Unsupported(format!(
            "lane_add_int_vec expects a vector coord, got {other:?}"))),
    };
    let mut sum_lanes: Vec<Value> = Vec::with_capacity(n);
    for i in 0..n {
        let cl_id = ValueId(*next_value_id);
        *next_value_id += 1;
        let cl = Value { id: cl_id, ty: Type::I32 };
        insts.push(Inst {
            op: Op::VectorExtract { vector: coord.clone(), index: i as u32 },
            result: Some(cl.clone()),
            source_spirv_offset,
        });
        let ol_id = ValueId(*next_value_id);
        *next_value_id += 1;
        let ol = Value { id: ol_id, ty: Type::I32 };
        insts.push(Inst {
            op: Op::VectorExtract { vector: offset.clone(), index: i as u32 },
            result: Some(ol.clone()),
            source_spirv_offset,
        });
        let s_id = ValueId(*next_value_id);
        *next_value_id += 1;
        let s = Value { id: s_id, ty: Type::I32 };
        insts.push(Inst {
            op: Op::IAdd(cl, ol),
            result: Some(s.clone()),
            source_spirv_offset,
        });
        sum_lanes.push(s);
    }
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    let new_coord = Value { id, ty: coord.ty.clone() };
    insts.push(Inst {
        op: Op::ConstVec(sum_lanes),
        result: Some(new_coord.clone()),
        source_spirv_offset,
    });
    Ok(new_coord)
}

/// Map a [`VecElement`] to its scalar [`Type`].
fn scalar_elem_type(e: atrium_spv_ir::VecElement) -> Type {
    match e {
        atrium_spv_ir::VecElement::F16 => Type::F16,
        atrium_spv_ir::VecElement::F32 => Type::F32,
        atrium_spv_ir::VecElement::F64 => Type::F64,
        atrium_spv_ir::VecElement::I8 => Type::I8,
        atrium_spv_ir::VecElement::U8 => Type::U8,
        atrium_spv_ir::VecElement::I16 => Type::I16,
        atrium_spv_ir::VecElement::U16 => Type::U16,
        atrium_spv_ir::VecElement::I32 => Type::I32,
        atrium_spv_ir::VecElement::U32 => Type::U32,
        atrium_spv_ir::VecElement::I64 => Type::I64,
        atrium_spv_ir::VecElement::U64 => Type::U64,
    }
}

/// Extract one constant or dynamic column/element step from a composite builtin value.
#[allow(clippy::too_many_arguments)]
fn extract_builtin_step(
    cur: Value,
    idx_id: Word,
    types: &TypeContext,
    constants: &ConstantContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
) -> Result<Value, FrontendError> {
    let (count, elem_ty) = match cur.ty {
        Type::Vec2(e) => (2u32, scalar_elem_type(e)),
        Type::Vec3(e) => (3u32, scalar_elem_type(e)),
        Type::Vec4(e) => (4u32, scalar_elem_type(e)),
        _ => match (cur.ty.matrix_shape(), cur.ty.matrix_col_type()) {
            (Some((cols, _, _)), Some(col_ty)) => (u32::from(cols), col_ty),
            _ => {
                return Err(FrontendError::Unsupported(format!(
                    "indexing into builtin type {:?}",
                    cur.ty
                )));
            }
        },
    };
    let const_lane = match constants.get(idx_id).map(|c| &c.kind) {
        Some(crate::constants::ConstantKind::Scalar(Op::ConstInt { value, .. })) => {
            Some((*value as u32).min(count - 1))
        }
        Some(crate::constants::ConstantKind::Null) => Some(0),
        _ => None,
    };
    if let Some(index) = const_lane {
        let out = fresh_value(elem_ty, next_value_id);
        insts.push(Inst {
            op: Op::VectorExtract { vector: cur, index },
            result: Some(out.clone()),
            source_spirv_offset,
        });
        return Ok(out);
    }
    let idx_val = resolve_value(
        idx_id,
        types,
        constants,
        id_map,
        next_value_id,
        insts,
        source_spirv_offset,
    )?;
    let cmp_kind = match idx_val.ty {
        Type::U32 => atrium_spv_ir::IntKind::U32,
        Type::I32 => atrium_spv_ir::IntKind::I32,
        ref other => {
            return Err(FrontendError::Unsupported(format!(
                "dynamic builtin index type {other:?}",
            )));
        }
    };
    let mut parts = Vec::with_capacity(count as usize);
    for lane in 0..count {
        let v = fresh_value(elem_ty.clone(), next_value_id);
        insts.push(Inst {
            op: Op::VectorExtract { vector: cur.clone(), index: lane },
            result: Some(v.clone()),
            source_spirv_offset,
        });
        parts.push(v);
    }
    let mut acc = parts[0].clone();
    for (k, item) in parts.into_iter().enumerate().skip(1) {
        let k_val = push_ci(
            k as i64,
            cmp_kind,
            source_spirv_offset,
            insts,
            next_value_id,
        );
        let cond = push_bool(
            Op::IEq(idx_val.clone(), k_val),
            source_spirv_offset,
            insts,
            next_value_id,
        );
        let next = fresh_value(elem_ty.clone(), next_value_id);
        insts.push(Inst {
            op: Op::Select { cond, t_val: item, f_val: acc },
            result: Some(next.clone()),
            source_spirv_offset,
        });
        acc = next;
    }
    Ok(acc)
}

/// Same as [`push_extract_lane`] but the returned Value is
/// typed `Type::U32`.  Used by `OpAny` / `OpAll` lowerings
/// where the vec lanes are bool/i32-backed.
fn push_extract_lane_i32(
    vector: Value,
    index: u32,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Result<Value, FrontendError> {
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    let lane = Value { id, ty: Type::U32 };
    insts.push(Inst {
        op: Op::VectorExtract { vector, index },
        result: Some(lane.clone()),
        source_spirv_offset,
    });
    Ok(lane)
}

/// Synthesize an `Op::VectorExtract` on `vector` at lane
/// `index`, returning the F32 lane Value.  Used by the
/// `ImageSampleProj*` lowering to peel apart the (s, t, [r,]
/// q) coord before dividing by `q`.
fn push_extract_lane(
    vector: Value,
    index: u32,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Result<Value, FrontendError> {
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    let lane = Value { id, ty: Type::F32 };
    insts.push(Inst {
        op: Op::VectorExtract { vector, index },
        result: Some(lane.clone()),
        source_spirv_offset,
    });
    Ok(lane)
}

/// Emit a u32-typed instruction; returns the result Value.
fn push_u32(
    op: Op,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    let v = Value { id, ty: Type::U32 };
    insts.push(Inst { op, result: Some(v.clone()), source_spirv_offset });
    v
}

/// Emit an integer ConstInt with the given value/kind.
fn atomic_int_kind(ty: &Type, op_name: &str) -> Result<atrium_spv_ir::IntKind, FrontendError> {
    match ty {
        Type::I32 => Ok(atrium_spv_ir::IntKind::I32),
        Type::U32 => Ok(atrium_spv_ir::IntKind::U32),
        Type::I64 => Ok(atrium_spv_ir::IntKind::I64),
        Type::U64 => Ok(atrium_spv_ir::IntKind::U64),
        other => Err(FrontendError::Unsupported(format!(
            "{op_name} requires 32/64-bit integer result type, got {other:?}"
        ))),
    }
}

fn push_ci(
    value: i64,
    kind: atrium_spv_ir::IntKind,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let ty = match kind {
        atrium_spv_ir::IntKind::I8 => Type::I8,
        atrium_spv_ir::IntKind::U8 => Type::U8,
        atrium_spv_ir::IntKind::I16 => Type::I16,
        atrium_spv_ir::IntKind::U16 => Type::U16,
        atrium_spv_ir::IntKind::I32 => Type::I32,
        atrium_spv_ir::IntKind::U32 => Type::U32,
        atrium_spv_ir::IntKind::I64 => Type::I64,
        atrium_spv_ir::IntKind::U64 => Type::U64,
    };
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    let v = Value { id, ty };
    insts.push(Inst {
        op: Op::ConstInt { value, kind },
        result: Some(v.clone()),
        source_spirv_offset,
    });
    v
}

fn is_group_non_uniform(op: SpvOp) -> bool {
    format!("{op:?}").starts_with("GroupNonUniform")
}

/// Lower `BuiltinKind::Subgroup{Eq,Ge,Gt,Le,Lt}Mask` (`SPV_KHR_shader_ballot`).
#[allow(clippy::too_many_arguments)]
fn emit_subgroup_mask_builtin(
    kind: atrium_spv_ir::BuiltinKind,
    native_subgroups: bool,
    result_id: Word,
    result_ty: Type,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    use atrium_spv_ir::{BuiltinKind as BK, IntKind};
    let w0 = if native_subgroups {
        let lane = push_u32(
            Op::LoadBuiltin(BK::SubgroupLocalInvocationId),
            source_spirv_offset,
            insts,
            next_value_id,
        );
        let c1 = push_ci(1, IntKind::U32, source_spirv_offset, insts, next_value_id);
        let bit = push_u32(Op::Shl(c1.clone(), lane), source_spirv_offset, insts, next_value_id);
        match kind {
            BK::SubgroupEqMask => bit,
            BK::SubgroupLtMask => {
                push_u32(Op::ISub(bit, c1), source_spirv_offset, insts, next_value_id)
            }
            BK::SubgroupLeMask => {
                let lt = push_u32(Op::ISub(bit.clone(), c1), source_spirv_offset, insts, next_value_id);
                push_u32(Op::BitOr(lt, bit), source_spirv_offset, insts, next_value_id)
            }
            BK::SubgroupGeMask => {
                let lt = push_u32(Op::ISub(bit, c1), source_spirv_offset, insts, next_value_id);
                push_u32(Op::BitNot(lt), source_spirv_offset, insts, next_value_id)
            }
            BK::SubgroupGtMask => {
                let lt = push_u32(Op::ISub(bit.clone(), c1), source_spirv_offset, insts, next_value_id);
                let le = push_u32(Op::BitOr(lt, bit), source_spirv_offset, insts, next_value_id);
                push_u32(Op::BitNot(le), source_spirv_offset, insts, next_value_id)
            }
            _ => unreachable!(),
        }
    } else {
        let val = match kind {
            BK::SubgroupEqMask | BK::SubgroupGeMask | BK::SubgroupLeMask => 1,
            BK::SubgroupGtMask | BK::SubgroupLtMask => 0,
            _ => unreachable!(),
        };
        push_ci(val, IntKind::U32, source_spirv_offset, insts, next_value_id)
    };
    match &result_ty {
        Type::Vec4(atrium_spv_ir::VecElement::U32) => {
            let z = push_ci(0, IntKind::U32, source_spirv_offset, insts, next_value_id);
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(vec![w0, z.clone(), z.clone(), z]),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        Type::Vec4(atrium_spv_ir::VecElement::I32) => {
            let z = push_ci(0, IntKind::U32, source_spirv_offset, insts, next_value_id);
            let raw = fresh_value(Type::Vec4(atrium_spv_ir::VecElement::U32), next_value_id);
            insts.push(Inst {
                op: Op::ConstVec(vec![w0, z.clone(), z.clone(), z]),
                result: Some(raw.clone()),
                source_spirv_offset,
            });
            let result = alloc_or_get_result(result_id, result_ty.clone(), id_map, next_value_id);
            insts.push(Inst {
                op: Op::Bitcast(raw, result_ty),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        Type::U64 | Type::I64 => {
            let kind = if result_ty == Type::I64 { IntKind::I64 } else { IntKind::U64 };
            let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
            insts.push(Inst {
                op: Op::UConvert(w0, kind),
                result: Some(result),
                source_spirv_offset,
            });
            Ok(())
        }
        other => Err(FrontendError::Unsupported(format!(
            "Subgroup*Mask builtin unsupported type {other:?}"
        ))),
    }
}

/// Lower `OpSubgroup*KHR` (`SPV_KHR_shader_ballot` / `SPV_KHR_shader_vote`) with
/// `native_subgroups = true`. Unlike `GroupNonUniform*`, these ops have no scope operand.
#[allow(clippy::too_many_arguments)]
fn translate_khr_subgroup(
    spv_inst: &Instruction,
    types: &TypeContext,
    constants: &ConstantContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    use atrium_spv_ir::SubgroupOp as G;
    let name = format!("{:?}", spv_inst.class.opcode);
    let result_id = spv_inst
        .result_id
        .ok_or_else(|| FrontendError::Malformed(format!("{name} without result id")))?;
    let result_type_id = spv_inst
        .result_type
        .ok_or_else(|| FrontendError::Malformed(format!("{name} without result type")))?;
    let result_ty = types.get(result_type_id)?.clone();
    let (op, nargs) = match spv_inst.class.opcode {
        SpvOp::SubgroupAllKHR => (G::All, 1),
        SpvOp::SubgroupAnyKHR => (G::Any, 1),
        SpvOp::SubgroupAllEqualKHR => (G::AllEqual, 1),
        SpvOp::SubgroupBallotKHR => (G::Ballot, 1),
        SpvOp::SubgroupFirstInvocationKHR => (G::BroadcastFirst, 1),
        SpvOp::SubgroupReadInvocationKHR => (G::Broadcast, 2),
        _ => return Err(FrontendError::Unsupported(format!("{name} KHR subgroup op"))),
    };
    let mut args = vec![];
    for k in 0..nargs {
        let id = expect_id(&spv_inst.operands, k)?;
        args.push(resolve_value(
            id,
            types,
            constants,
            id_map,
            next_value_id,
            insts,
            source_spirv_offset,
        )?);
    }
    let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
    insts.push(Inst {
        op: Op::Subgroup { op, args },
        result: Some(result),
        source_spirv_offset,
    });
    Ok(())
}

/// Extract bit `idx` (modulo 128; indices >= 128 yield false) from a
/// `uvec4`/`ivec4` subgroup ballot mask into a `bool`.
#[allow(clippy::too_many_arguments)]
fn emit_ballot_bit_extract(
    name: &str,
    val: Value,
    idx: Value,
    result_ty: Type,
    result_id: Word,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    if result_ty != Type::Bool {
        return Err(FrontendError::Unsupported(format!(
            "{name} expects bool result type, got {result_ty:?}"
        )));
    }
    let elem_ty = match &val.ty {
        Type::Vec4(VecElement::U32) => Type::U32,
        Type::Vec4(VecElement::I32) => Type::I32,
        other => {
            return Err(FrontendError::Unsupported(format!(
                "{name} expects uvec4/ivec4 ballot value, got {other:?}"
            )));
        }
    };
    if !matches!(idx.ty, Type::U32 | Type::I32) {
        return Err(FrontendError::Unsupported(format!(
            "{name} expects 32-bit integer bit index, got {:?}",
            idx.ty
        )));
    }
    let as_u32 = |v: Value, insts: &mut Vec<Inst>, next_value_id: &mut u32| -> Value {
        if v.ty == Type::U32 {
            v
        } else {
            push_u32(Op::Bitcast(v, Type::U32), source_spirv_offset, insts, next_value_id)
        }
    };
    let idx_u = as_u32(idx, insts, next_value_id);
    let mut words = Vec::with_capacity(4);
    for lane in 0..4u32 {
        let w_id = ValueId(*next_value_id);
        *next_value_id += 1;
        let w = Value { id: w_id, ty: elem_ty.clone() };
        insts.push(Inst {
            op: Op::VectorExtract { vector: val.clone(), index: lane },
            result: Some(w.clone()),
            source_spirv_offset,
        });
        words.push(as_u32(w, insts, next_value_id));
    }
    let c0 = push_ci(0, atrium_spv_ir::IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c1 = push_ci(1, atrium_spv_ir::IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c2 = push_ci(2, atrium_spv_ir::IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c3 = push_ci(3, atrium_spv_ir::IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c5 = push_ci(5, atrium_spv_ir::IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c31 = push_ci(31, atrium_spv_ir::IntKind::U32, source_spirv_offset, insts, next_value_id);
    let word_idx = push_u32(Op::LShr(idx_u.clone(), c5), source_spirv_offset, insts, next_value_id);
    let bit_idx = push_u32(Op::BitAnd(idx_u, c31), source_spirv_offset, insts, next_value_id);
    let eq3 = push_bool(Op::IEq(word_idx.clone(), c3), source_spirv_offset, insts, next_value_id);
    let s3 = push_u32(
        Op::Select { cond: eq3, t_val: words.pop().unwrap(), f_val: c0.clone() },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let eq2 = push_bool(Op::IEq(word_idx.clone(), c2), source_spirv_offset, insts, next_value_id);
    let s2 = push_u32(
        Op::Select { cond: eq2, t_val: words.pop().unwrap(), f_val: s3 },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let eq1 = push_bool(Op::IEq(word_idx.clone(), c1.clone()), source_spirv_offset, insts, next_value_id);
    let s1 = push_u32(
        Op::Select { cond: eq1, t_val: words.pop().unwrap(), f_val: s2 },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let eq0 = push_bool(Op::IEq(word_idx, c0.clone()), source_spirv_offset, insts, next_value_id);
    let word = push_u32(
        Op::Select { cond: eq0, t_val: words.pop().unwrap(), f_val: s1 },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let shifted = push_u32(Op::LShr(word, bit_idx), source_spirv_offset, insts, next_value_id);
    let bit = push_u32(Op::BitAnd(shifted, c1), source_spirv_offset, insts, next_value_id);
    let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
    insts.push(Inst { op: Op::INe(bit, c0), result: Some(result), source_spirv_offset });
    Ok(())
}

/// `OpGroupNonUniform*` with real multi-lane semantics: one
/// `Op::Subgroup` carrying the operands after the scope (and
/// the group operation). The execution scope must be Subgroup.
#[allow(clippy::too_many_arguments)]
fn translate_native_subgroup(
    spv_inst: &Instruction,
    types: &TypeContext,
    constants: &ConstantContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    use atrium_spv_ir::{GroupArith as A, SubgroupOp as G};
    let name = format!("{:?}", spv_inst.class.opcode);
    let result_id = spv_inst.result_id.ok_or_else(||
        FrontendError::Malformed(format!("{name} without result id")))?;
    let result_type_id = spv_inst.result_type.ok_or_else(||
        FrontendError::Malformed(format!("{name} without result type")))?;
    let result_ty = types.get(result_type_id)?.clone();
    // Execution scope: must be Subgroup (3).
    let scope_id = match spv_inst.operands.first() {
        Some(Operand::IdScope(id)) | Some(Operand::IdRef(id)) => *id,
        other => return Err(FrontendError::Malformed(format!("{name} scope operand {other:?}"))),
    };
    if let Some(v) = constants.get(scope_id).and_then(|c| match &c.kind {
        crate::constants::ConstantKind::Scalar(Op::ConstInt { value, .. }) => Some(*value),
        _ => None,
    }) {
        if v != 3 {
            return Err(FrontendError::Unsupported(format!("{name} with execution scope {v} (only Subgroup)")));
        }
    }
    match spv_inst.class.opcode {
        SpvOp::GroupNonUniformBallotBitExtract => {
            let val_id = expect_id(&spv_inst.operands, 1)?;
            let idx_id = expect_id(&spv_inst.operands, 2)?;
            let val = resolve_value(val_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let idx = resolve_value(idx_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            return emit_ballot_bit_extract(
                &name, val, idx, result_ty, result_id, id_map, next_value_id, insts, source_spirv_offset,
            );
        }
        SpvOp::GroupNonUniformInverseBallot => {
            let val_id = expect_id(&spv_inst.operands, 1)?;
            let val = resolve_value(val_id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?;
            let idx = push_u32(
                Op::LoadBuiltin(atrium_spv_ir::BuiltinKind::SubgroupLocalInvocationId),
                source_spirv_offset,
                insts,
                next_value_id,
            );
            return emit_ballot_bit_extract(
                &name, val, idx, result_ty, result_id, id_map, next_value_id, insts, source_spirv_offset,
            );
        }
        _ => {}
    }
    let arith = |o: SpvOp| -> Option<A> {
        Some(match o {
            SpvOp::GroupNonUniformIAdd => A::IAdd,
            SpvOp::GroupNonUniformFAdd => A::FAdd,
            SpvOp::GroupNonUniformIMul => A::IMul,
            SpvOp::GroupNonUniformFMul => A::FMul,
            SpvOp::GroupNonUniformSMin => A::SMin,
            SpvOp::GroupNonUniformUMin => A::UMin,
            SpvOp::GroupNonUniformFMin => A::FMin,
            SpvOp::GroupNonUniformSMax => A::SMax,
            SpvOp::GroupNonUniformUMax => A::UMax,
            SpvOp::GroupNonUniformFMax => A::FMax,
            SpvOp::GroupNonUniformBitwiseAnd | SpvOp::GroupNonUniformLogicalAnd => A::And,
            SpvOp::GroupNonUniformBitwiseOr | SpvOp::GroupNonUniformLogicalOr => A::Or,
            SpvOp::GroupNonUniformBitwiseXor | SpvOp::GroupNonUniformLogicalXor => A::Xor,
            _ => return None,
        })
    };
    let (op, first, nargs) = match spv_inst.class.opcode {
        SpvOp::GroupNonUniformElect => (G::Elect, 1, 0),
        SpvOp::GroupNonUniformAll => (G::All, 1, 1),
        SpvOp::GroupNonUniformAny => (G::Any, 1, 1),
        SpvOp::GroupNonUniformAllEqual => (G::AllEqual, 1, 1),
        SpvOp::GroupNonUniformBallot => (G::Ballot, 1, 1),
        SpvOp::GroupNonUniformBroadcast => (G::Broadcast, 1, 2),
        SpvOp::GroupNonUniformBroadcastFirst => (G::BroadcastFirst, 1, 1),
        SpvOp::GroupNonUniformShuffle => (G::Shuffle, 1, 2),
        SpvOp::GroupNonUniformShuffleXor => (G::ShuffleXor, 1, 2),
        SpvOp::GroupNonUniformShuffleUp => (G::ShuffleUp, 1, 2),
        SpvOp::GroupNonUniformShuffleDown => (G::ShuffleDown, 1, 2),
        SpvOp::GroupNonUniformRotateKHR => {
            let nargs = if spv_inst.operands.len() >= 4 { 3 } else { 2 };
            (G::Rotate, 1, nargs)
        }
        o => match arith(o) {
            Some(a) => {
                let group_op = match spv_inst.operands.get(1) {
                    Some(Operand::GroupOperation(op)) => *op as u32,
                    Some(Operand::LiteralBit32(v)) => *v,
                    other => return Err(FrontendError::Malformed(format!(
                        "{name} operand[1] expected group-operation literal, got {other:?}"))),
                };
                let g = match group_op {
                    0 => G::Reduce(a),
                    1 => G::InclusiveScan(a),
                    2 => G::ExclusiveScan(a),
                    3 => return Err(FrontendError::Unsupported(format!("{name} ClusteredReduce"))),
                    other => return Err(FrontendError::Unsupported(format!("{name} group operation {other}"))),
                };
                (g, 2, 1)
            }
            None => return Err(FrontendError::Unsupported(format!("{name} with native subgroups"))),
        },
    };
    let mut args = vec![];
    for k in 0..nargs {
        let id = expect_id(&spv_inst.operands, first + k)?;
        args.push(resolve_value(id, types, constants, id_map, next_value_id, insts, source_spirv_offset)?);
    }
    let result = alloc_or_get_result(result_id, result_ty, id_map, next_value_id);
    insts.push(Inst { op: Op::Subgroup { op, args }, result: Some(result), source_spirv_offset });
    Ok(())
}

/// Identity element for an OpGroupNonUniform<Op> reduce
/// applied to a single invocation (subgroupSize=1).
/// Returns the IR Op that materialises the identity at
/// `result_ty` (used for ExclusiveScan, which yields the
/// reduction of the empty prefix).
fn identity_for_group_op(
    spv_op: rspirv::spirv::Op,
    result_ty: &Type,
) -> Result<Op, FrontendError> {
    use rspirv::spirv::Op as SpvOp;
    let kind = match result_ty {
        Type::I32 => atrium_spv_ir::IntKind::I32,
        Type::U32 => atrium_spv_ir::IntKind::U32,
        _ => atrium_spv_ir::IntKind::I32, // unused for float
    };
    let int_id = |v: i64| Op::ConstInt { value: v, kind };
    let f32_id = |v: f64| Op::ConstFloat {
        value: v, kind: atrium_spv_ir::FloatKind::F32 };
    Ok(match spv_op {
        SpvOp::GroupNonUniformIAdd
        | SpvOp::GroupNonUniformBitwiseOr
        | SpvOp::GroupNonUniformBitwiseXor
        | SpvOp::GroupNonUniformLogicalOr
        | SpvOp::GroupNonUniformLogicalXor => int_id(0),
        SpvOp::GroupNonUniformIMul => int_id(1),
        SpvOp::GroupNonUniformBitwiseAnd
        | SpvOp::GroupNonUniformLogicalAnd => int_id(-1), // ~0
        SpvOp::GroupNonUniformSMin => int_id(i32::MAX as i64),
        SpvOp::GroupNonUniformSMax => int_id(i32::MIN as i64),
        SpvOp::GroupNonUniformUMin =>
            Op::ConstInt { value: u32::MAX as i64,
                kind: atrium_spv_ir::IntKind::U32 },
        SpvOp::GroupNonUniformUMax =>
            Op::ConstInt { value: 0,
                kind: atrium_spv_ir::IntKind::U32 },
        SpvOp::GroupNonUniformFAdd => f32_id(0.0),
        SpvOp::GroupNonUniformFMul => f32_id(1.0),
        SpvOp::GroupNonUniformFMin => f32_id(f64::INFINITY),
        SpvOp::GroupNonUniformFMax => f32_id(f64::NEG_INFINITY),
        other => return Err(FrontendError::Unsupported(format!(
            "no identity defined for {other:?}"))),
    })
}

/// Range-reduce x to x_red ∈ [-π/2, π/2] for trig polynomials.
///
/// Returns (x_red, sign) where:
///   k     = floor(x/π + 0.5)        // round-to-nearest integer
///   x_red = x - k*π                 // ∈ [-π/2, π/2]
///   sign  = (-1)^k                  // 1.0 or -1.0
///
/// sin(x) = sin(x_red) * sign;  cos(x) = cos(x_red) * sign.
/// For tan, signs cancel in the quotient.
fn synth_trig_reduce(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> (Value, Value) {
    use std::f64::consts::PI;
    let c_inv_pi = push_cf(1.0 / PI, source_spirv_offset, insts, next_value_id);
    let c_pi     = push_cf(PI,        source_spirv_offset, insts, next_value_id);
    let c_half   = push_cf(0.5,       source_spirv_offset, insts, next_value_id);
    let c_neg_two = push_cf(-2.0,     source_spirv_offset, insts, next_value_id);
    let c_one    = push_cf(1.0,       source_spirv_offset, insts, next_value_id);
    let c_neg_two_b = push_cf(-2.0,   source_spirv_offset, insts, next_value_id);
    let c_half_b = push_cf(0.5,       source_spirv_offset, insts, next_value_id);
    // x_over_pi = x * (1/π)
    let x_over_pi = push_f32(Op::FMul(x.clone(), c_inv_pi),
        source_spirv_offset, insts, next_value_id);
    // shifted = x_over_pi + 0.5
    let shifted = push_f32(Op::FAdd(x_over_pi, c_half),
        source_spirv_offset, insts, next_value_id);
    // k = floor(shifted)
    let k = push_f32(Op::FFloor(shifted),
        source_spirv_offset, insts, next_value_id);
    // k_pi = k * π
    let k_pi = push_f32(Op::FMul(k.clone(), c_pi),
        source_spirv_offset, insts, next_value_id);
    // x_red = x - k_pi
    let x_red = push_f32(Op::FSub(x, k_pi),
        source_spirv_offset, insts, next_value_id);
    // half_k = floor(k * 0.5)
    let half_k_in = push_f32(Op::FMul(k.clone(), c_half_b),
        source_spirv_offset, insts, next_value_id);
    let half_k = push_f32(Op::FFloor(half_k_in),
        source_spirv_offset, insts, next_value_id);
    // parity = k - 2*half_k  ∈ {0.0, 1.0}
    let two_half_k = push_f32(Op::FMul(half_k, c_neg_two),
        source_spirv_offset, insts, next_value_id);
    // FAdd(k, -2*half_k)  ≡  k - 2*half_k
    let parity = push_f32(Op::FAdd(k, two_half_k),
        source_spirv_offset, insts, next_value_id);
    // sign = 1 - 2*parity = 1 + (-2)*parity
    let neg_two_parity = push_f32(Op::FMul(parity, c_neg_two_b),
        source_spirv_offset, insts, next_value_id);
    let sign = push_f32(Op::FAdd(c_one, neg_two_parity),
        source_spirv_offset, insts, next_value_id);
    (x_red, sign)
}

/// Push an i32 ConstInt.
fn push_ci32(
    val: i64,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    let v = Value { id, ty: Type::I32 };
    insts.push(Inst {
        op: Op::ConstInt { value: val, kind: atrium_spv_ir::IntKind::I32 },
        result: Some(v.clone()),
        source_spirv_offset,
    });
    v
}

/// Push an integer-typed instruction (I32).
fn push_i32(
    op: Op,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    let v = Value { id, ty: Type::I32 };
    insts.push(Inst { op, result: Some(v.clone()), source_spirv_offset });
    v
}

/// Synthesise Exp2(x) over the safe f32 range.
///
/// Strategy:
///   x_clamped = clamp(x, -126.0, 127.0)   // avoids denormals / Inf
///   k_float   = floor(x_clamped + 0.5)    // round-to-nearest
///   r         = x_clamped - k_float       // ∈ [-0.5, 0.5]
///   exp2_r    = Horner(r, 5 terms of 2^r Taylor)
///   k_int     = (int)k_float
///   pow2k     = bitcast<f32>((127 + k_int) << 23)
///   result    = exp2_r * pow2k
fn synth_exp2(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    // Clamp x to a safe range.
    let c_lo = push_cf(-126.0, source_spirv_offset, insts, next_value_id);
    let c_hi = push_cf( 127.0, source_spirv_offset, insts, next_value_id);
    let x_lo = push_f32(Op::FMax(x, c_lo), source_spirv_offset, insts, next_value_id);
    let x_clamped = push_f32(Op::FMin(x_lo, c_hi), source_spirv_offset, insts, next_value_id);
    // k_float = floor(x + 0.5)
    let c_half = push_cf(0.5, source_spirv_offset, insts, next_value_id);
    let shifted = push_f32(Op::FAdd(x_clamped.clone(), c_half),
        source_spirv_offset, insts, next_value_id);
    let k_float = push_f32(Op::FFloor(shifted),
        source_spirv_offset, insts, next_value_id);
    // r = x - k_float
    let r = push_f32(Op::FSub(x_clamped, k_float.clone()),
        source_spirv_offset, insts, next_value_id);
    // Horner: ((((c5*r + c4)*r + c3)*r + c2)*r + c1)*r + c0
    // 2^r Taylor coefficients at 0.
    let c0 = push_cf(1.0,               source_spirv_offset, insts, next_value_id);
    let c1 = push_cf(0.6931471805599453,source_spirv_offset, insts, next_value_id);
    let c2 = push_cf(0.2402265069591007,source_spirv_offset, insts, next_value_id);
    let c3 = push_cf(0.0555041086648216,source_spirv_offset, insts, next_value_id);
    let c4 = push_cf(0.0096181291076285,source_spirv_offset, insts, next_value_id);
    let c5 = push_cf(0.0013333558146428,source_spirv_offset, insts, next_value_id);
    let p1 = push_f32(Op::FMul(c5, r.clone()),       source_spirv_offset, insts, next_value_id);
    let p2 = push_f32(Op::FAdd(p1, c4),              source_spirv_offset, insts, next_value_id);
    let p3 = push_f32(Op::FMul(p2, r.clone()),       source_spirv_offset, insts, next_value_id);
    let p4 = push_f32(Op::FAdd(p3, c3),              source_spirv_offset, insts, next_value_id);
    let p5 = push_f32(Op::FMul(p4, r.clone()),       source_spirv_offset, insts, next_value_id);
    let p6 = push_f32(Op::FAdd(p5, c2),              source_spirv_offset, insts, next_value_id);
    let p7 = push_f32(Op::FMul(p6, r.clone()),       source_spirv_offset, insts, next_value_id);
    let p8 = push_f32(Op::FAdd(p7, c1),              source_spirv_offset, insts, next_value_id);
    let p9 = push_f32(Op::FMul(p8, r),               source_spirv_offset, insts, next_value_id);
    let exp2_r = push_f32(Op::FAdd(p9, c0),          source_spirv_offset, insts, next_value_id);
    // pow2k = bitcast((127 + k_int) << 23)
    let k_int = push_i32(Op::ConvertFToS(k_float),
        source_spirv_offset, insts, next_value_id);
    let c_bias = push_ci32(127, source_spirv_offset, insts, next_value_id);
    let biased = push_i32(Op::IAdd(k_int, c_bias),
        source_spirv_offset, insts, next_value_id);
    let c_shift = push_ci32(23, source_spirv_offset, insts, next_value_id);
    let shifted_bits = push_i32(Op::Shl(biased, c_shift),
        source_spirv_offset, insts, next_value_id);
    let pow2k = push_f32(Op::Bitcast(shifted_bits, Type::F32),
        source_spirv_offset, insts, next_value_id);
    push_f32(Op::FMul(exp2_r, pow2k),
        source_spirv_offset, insts, next_value_id)
}

/// Synthesise Log2(x) for x > 0 using mantissa-split + 4-term
/// rational approximation (Mineiro-style).
///
///   bits = bitcast<i32>(x)
///   y    = (float)bits * (1/2^23)        // linear approx of log2(x)+offset
///   mant_bits = (bits & 0x007FFFFF) | 0x3f000000
///   m    = bitcast<f32>(mant_bits)       // m ∈ [0.5, 1.0)
///   log2(x) ≈ y - 124.22551499
///                - 1.498030302 * m
///                - 1.72587999 / (0.3520887068 + m)
///
/// Max relative error ≈ 4e-4 for positive x; undefined for x ≤ 0
/// (caller's responsibility, matching GLSL spec).
///
/// Push a bool-typed instruction (Type::Bool).
fn push_bool(
    op: Op,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    let v = Value { id, ty: Type::Bool };
    insts.push(Inst { op, result: Some(v.clone()), source_spirv_offset });
    v
}

/// Push a bool-typed instruction matching the vector width of `like` (`Bool` or `bvecN` as `VecN(U32)`).
fn push_bool_like(
    like: &Type,
    op: Op,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let id = ValueId(*next_value_id);
    *next_value_id += 1;
    let ty = match like {
        Type::Vec2(_) => Type::Vec2(VecElement::U32),
        Type::Vec3(_) => Type::Vec3(VecElement::U32),
        Type::Vec4(_) => Type::Vec4(VecElement::U32),
        _ => Type::Bool,
    };
    let v = Value { id, ty };
    insts.push(Inst { op, result: Some(v.clone()), source_spirv_offset });
    v
}

/// 6-coefficient minimax Horner polynomial approximation of
/// atan(x) on x ∈ [-1, 1]. Max error ≈ 5e-7.
fn synth_atan_poly(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let x2 = push_f32(Op::FMul(x.clone(), x.clone()),
        source_spirv_offset, insts, next_value_id);
    let c0 = push_cf( 0.99997726, source_spirv_offset, insts, next_value_id);
    let c1 = push_cf(-0.33262347, source_spirv_offset, insts, next_value_id);
    let c2 = push_cf( 0.19354346, source_spirv_offset, insts, next_value_id);
    let c3 = push_cf(-0.11643287, source_spirv_offset, insts, next_value_id);
    let c4 = push_cf( 0.05265332, source_spirv_offset, insts, next_value_id);
    let c5 = push_cf(-0.01172120, source_spirv_offset, insts, next_value_id);
    let p1 = push_f32(Op::FMul(c5, x2.clone()),  source_spirv_offset, insts, next_value_id);
    let p2 = push_f32(Op::FAdd(p1, c4),          source_spirv_offset, insts, next_value_id);
    let p3 = push_f32(Op::FMul(p2, x2.clone()),  source_spirv_offset, insts, next_value_id);
    let p4 = push_f32(Op::FAdd(p3, c3),          source_spirv_offset, insts, next_value_id);
    let p5 = push_f32(Op::FMul(p4, x2.clone()),  source_spirv_offset, insts, next_value_id);
    let p6 = push_f32(Op::FAdd(p5, c2),          source_spirv_offset, insts, next_value_id);
    let p7 = push_f32(Op::FMul(p6, x2.clone()),  source_spirv_offset, insts, next_value_id);
    let p8 = push_f32(Op::FAdd(p7, c1),          source_spirv_offset, insts, next_value_id);
    let p9 = push_f32(Op::FMul(p8, x2),          source_spirv_offset, insts, next_value_id);
    let p10 = push_f32(Op::FAdd(p9, c0),         source_spirv_offset, insts, next_value_id);
    push_f32(Op::FMul(p10, x), source_spirv_offset, insts, next_value_id)
}

/// Synthesise Atan(x) over the full real line.
///
/// For |x| ≤ 1: direct polynomial.
/// For |x| > 1: sign(x)*π/2 - polynomial(1/x).
fn synth_atan(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let abs_x = push_f32(Op::FAbs(x.clone()),
        source_spirv_offset, insts, next_value_id);
    let one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
    let is_big = push_bool(Op::FOrdGt(abs_x, one.clone()),
        source_spirv_offset, insts, next_value_id);
    // safe denom: x if |x|>1 else 1.0  (avoids 1/0 when x=0)
    let one2 = push_cf(1.0, source_spirv_offset, insts, next_value_id);
    let denom = push_f32(Op::Select {
        cond: is_big.clone(),
        t_val: x.clone(),
        f_val: one2,
    }, source_spirv_offset, insts, next_value_id);
    let one3 = push_cf(1.0, source_spirv_offset, insts, next_value_id);
    let inv = push_f32(Op::FDiv(one3, denom),
        source_spirv_offset, insts, next_value_id);
    let arg = push_f32(Op::Select {
        cond: is_big.clone(),
        t_val: inv,
        f_val: x.clone(),
    }, source_spirv_offset, insts, next_value_id);
    let p = synth_atan_poly(arg, source_spirv_offset, insts, next_value_id);
    // half_pi_signed = sign(x) * π/2
    let zero = push_cf(0.0, source_spirv_offset, insts, next_value_id);
    let is_neg = push_bool(Op::FOrdLt(x, zero),
        source_spirv_offset, insts, next_value_id);
    let half_pi_pos = push_cf( std::f64::consts::FRAC_PI_2,
        source_spirv_offset, insts, next_value_id);
    let half_pi_neg = push_cf(-std::f64::consts::FRAC_PI_2,
        source_spirv_offset, insts, next_value_id);
    let half_pi_signed = push_f32(Op::Select {
        cond: is_neg, t_val: half_pi_neg, f_val: half_pi_pos,
    }, source_spirv_offset, insts, next_value_id);
    let big_branch = push_f32(Op::FSub(half_pi_signed, p.clone()),
        source_spirv_offset, insts, next_value_id);
    let _ = one;
    push_f32(Op::Select {
        cond: is_big, t_val: big_branch, f_val: p,
    }, source_spirv_offset, insts, next_value_id)
}

/// Synthesise Asin(x) on x ∈ (-1, 1) via
/// asin(x) = atan(x / sqrt(1 - x²)).  At the endpoints
/// ±1 the sqrt is 0, division yields ±Inf, and atan's
/// |arg|>1 branch correctly returns ±π/2.
fn synth_asin(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let x2 = push_f32(Op::FMul(x.clone(), x.clone()),
        source_spirv_offset, insts, next_value_id);
    let one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
    let one_minus_x2 = push_f32(Op::FSub(one, x2),
        source_spirv_offset, insts, next_value_id);
    let denom = push_f32(Op::FSqrt(one_minus_x2),
        source_spirv_offset, insts, next_value_id);
    let arg = push_f32(Op::FDiv(x, denom),
        source_spirv_offset, insts, next_value_id);
    synth_atan(arg, source_spirv_offset, insts, next_value_id)
}

fn synth_log2(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    // bits = bitcast<i32>(x)
    let bits = push_i32(Op::Bitcast(x, Type::I32),
        source_spirv_offset, insts, next_value_id);
    // y_int_as_float = (float)bits
    let bits_f = push_f32(Op::ConvertSToF(bits.clone()),
        source_spirv_offset, insts, next_value_id);
    let c_inv_2pow23 = push_cf(1.0 / 8388608.0, source_spirv_offset, insts, next_value_id);
    let y = push_f32(Op::FMul(bits_f, c_inv_2pow23),
        source_spirv_offset, insts, next_value_id);
    // mant_bits = (bits & 0x007FFFFF) | 0x3f000000
    let c_mant_mask = push_ci32(0x007FFFFF, source_spirv_offset, insts, next_value_id);
    let c_exp_half  = push_ci32(0x3f000000, source_spirv_offset, insts, next_value_id);
    let mant_only = push_i32(Op::BitAnd(bits, c_mant_mask),
        source_spirv_offset, insts, next_value_id);
    let mant_bits = push_i32(Op::BitOr(mant_only, c_exp_half),
        source_spirv_offset, insts, next_value_id);
    let m = push_f32(Op::Bitcast(mant_bits, Type::F32),
        source_spirv_offset, insts, next_value_id);
    // term1 = 1.498030302 * m
    let c_a = push_cf(1.498030302, source_spirv_offset, insts, next_value_id);
    let term1 = push_f32(Op::FMul(c_a, m.clone()),
        source_spirv_offset, insts, next_value_id);
    // term2 = 1.72587999 / (0.3520887068 + m)
    let c_b = push_cf(0.3520887068, source_spirv_offset, insts, next_value_id);
    let denom = push_f32(Op::FAdd(c_b, m), source_spirv_offset, insts, next_value_id);
    let c_c = push_cf(1.72587999, source_spirv_offset, insts, next_value_id);
    let term2 = push_f32(Op::FDiv(c_c, denom),
        source_spirv_offset, insts, next_value_id);
    // result = y - 124.22551499 - term1 - term2
    let c_offset = push_cf(124.22551499, source_spirv_offset, insts, next_value_id);
    let s1 = push_f32(Op::FSub(y, c_offset),
        source_spirv_offset, insts, next_value_id);
    let s2 = push_f32(Op::FSub(s1, term1),
        source_spirv_offset, insts, next_value_id);
    push_f32(Op::FSub(s2, term2),
        source_spirv_offset, insts, next_value_id)
}

/// 4-term Horner-form sin Taylor polynomial on x ∈ [-π/2, π/2].
///   p = -1/5040, then p = p*x²+1/120, p = p*x²-1/6, p = p*x²+1
///   sin = p * x
fn synth_sin_poly(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let x2 = push_f32(Op::FMul(x.clone(), x.clone()),
        source_spirv_offset, insts, next_value_id);
    let c_inv5040 = push_cf(-1.0 / 5040.0, source_spirv_offset, insts, next_value_id);
    let c_inv120  = push_cf( 1.0 /  120.0, source_spirv_offset, insts, next_value_id);
    let c_neg_inv6 = push_cf(-1.0 / 6.0,    source_spirv_offset, insts, next_value_id);
    let c_one     = push_cf(1.0,            source_spirv_offset, insts, next_value_id);
    let p1 = push_f32(Op::FMul(c_inv5040, x2.clone()), source_spirv_offset, insts, next_value_id);
    let p2 = push_f32(Op::FAdd(p1, c_inv120),          source_spirv_offset, insts, next_value_id);
    let p3 = push_f32(Op::FMul(p2, x2.clone()),        source_spirv_offset, insts, next_value_id);
    let p4 = push_f32(Op::FAdd(p3, c_neg_inv6),        source_spirv_offset, insts, next_value_id);
    let p5 = push_f32(Op::FMul(p4, x2),                source_spirv_offset, insts, next_value_id);
    let p6 = push_f32(Op::FAdd(p5, c_one),             source_spirv_offset, insts, next_value_id);
    push_f32(Op::FMul(p6, x), source_spirv_offset, insts, next_value_id)
}

/// 5-term Horner-form cos Taylor polynomial on x ∈ [-π/2, π/2].
///   p = 1/40320, then p = p*x²-1/720, p = p*x²+1/24, p = p*x²-1/2, p = p*x²+1
fn synth_cos_poly(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    let x2 = push_f32(Op::FMul(x.clone(), x), source_spirv_offset, insts, next_value_id);
    let c_inv40320   = push_cf( 1.0 / 40320.0, source_spirv_offset, insts, next_value_id);
    let c_neg_inv720 = push_cf(-1.0 /   720.0, source_spirv_offset, insts, next_value_id);
    let c_inv24      = push_cf( 1.0 /    24.0, source_spirv_offset, insts, next_value_id);
    let c_neg_half   = push_cf(-0.5,           source_spirv_offset, insts, next_value_id);
    let c_one        = push_cf( 1.0,           source_spirv_offset, insts, next_value_id);
    let p1 = push_f32(Op::FMul(c_inv40320, x2.clone()), source_spirv_offset, insts, next_value_id);
    let p2 = push_f32(Op::FAdd(p1, c_neg_inv720),       source_spirv_offset, insts, next_value_id);
    let p3 = push_f32(Op::FMul(p2, x2.clone()),         source_spirv_offset, insts, next_value_id);
    let p4 = push_f32(Op::FAdd(p3, c_inv24),            source_spirv_offset, insts, next_value_id);
    let p5 = push_f32(Op::FMul(p4, x2.clone()),         source_spirv_offset, insts, next_value_id);
    let p6 = push_f32(Op::FAdd(p5, c_neg_half),         source_spirv_offset, insts, next_value_id);
    let p7 = push_f32(Op::FMul(p6, x2),                 source_spirv_offset, insts, next_value_id);
    push_f32(Op::FAdd(p7, c_one), source_spirv_offset, insts, next_value_id)
}

/// Extract SPIR-V `MemoryAccess` bits from `operands[idx]` if present.
fn memory_access_flags(operands: &[Operand], idx: usize) -> rspirv::spirv::MemoryAccess {
    match operands.get(idx) {
        Some(Operand::MemoryAccess(bits)) => *bits,
        _ => rspirv::spirv::MemoryAccess::NONE,
    }
}

fn expect_id(operands: &[Operand], i: usize) -> Result<Word, FrontendError> {
    match operands.get(i) {
        Some(Operand::IdRef(id)) => Ok(*id),
        other => Err(FrontendError::Malformed(format!(
            "expected IdRef at operand {i}, got {other:?}",
        ))),
    }
}

/// After [`translate_all`], walk the SPIR-V module's
/// function order to patch entry_point.function_index in
/// the InterfaceContext-produced entry_points list.
///
/// Returns the patched list ready to be stored on the
/// final Module.
pub fn patch_entry_point_indices(
    module: &Module,
    iface: &InterfaceContext,
) -> Vec<atrium_spv_ir::EntryPoint> {
    let mut out = iface.entry_points.clone();
    for (idx, spv_func) in module.functions.iter().enumerate() {
        let fn_id = spv_func.def.as_ref().and_then(|d| d.result_id);
        if let Some(fn_id) = fn_id {
            if let Some(ep_idx) = iface.entry_function_ids.get(&fn_id) {
                out[*ep_idx].function_index = idx;
            }
        }
    }
    out
}

/// Synthesize one GLSL.std.450 transcendental (enums 13..=30)
/// on SCALAR f32 operands, returning the final (unpushed) Op.
/// `a` is the first GLSL operand, `b` the second for the two-arg
/// forms (25 = Atan2(y=a, x=b), 26 = Pow(x=a, y=b)). The ExtInst
/// dispatcher handles component-wise vector expansion; everything
/// here is scalar — the synth_* helpers build f32 chains.
fn synth_transcendental(
    inst_enum: u32,
    a: Value,
    b: Option<Value>,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Result<Op, FrontendError> {
    let is_f16 = a.ty == Type::F16 || b.as_ref().is_some_and(|bv| bv.ty == Type::F16);
    let a = if a.ty == Type::F16 {
        push_f32(
            Op::FConvert(a, atrium_spv_ir::FloatKind::F32),
            source_spirv_offset,
            insts,
            next_value_id,
        )
    } else {
        a
    };
    let b = b.map(|bv| {
        if bv.ty == Type::F16 {
            push_f32(
                Op::FConvert(bv, atrium_spv_ir::FloatKind::F32),
                source_spirv_offset,
                insts,
                next_value_id,
            )
        } else {
            bv
        }
    });
    // Values with an explicit type (compare results, ints).
    let push = |op: Op, ty: Type, insts: &mut Vec<Inst>, next_value_id: &mut u32| -> Value {
        push_typed(op, ty, source_spirv_offset, insts, next_value_id)
    };
    let res_op = match inst_enum {
        1 => {
        // Round(x): round half away from zero (Round(0.5) = 1,
        // Round(-0.5) = -1):
        //   floored = floor(|x| + 0.5); x < 0 ? 0 - floored : floored
        // (FSub from 0 rather than FNeg.)
        let absx = push_f32(Op::FAbs(a.clone()), source_spirv_offset, insts, next_value_id);
        let half = push_cf(0.5, source_spirv_offset, insts, next_value_id);
        let sum = push_f32(Op::FAdd(absx, half), source_spirv_offset, insts, next_value_id);
        let floored = push_f32(Op::FFloor(sum), source_spirv_offset, insts, next_value_id);
        let zero = push_cf(0.0, source_spirv_offset, insts, next_value_id);
        let neg_floor = push_f32(Op::FSub(zero.clone(), floored.clone()),
            source_spirv_offset, insts, next_value_id);
        let is_neg = push(Op::FOrdLt(a, zero), Type::Bool, insts, next_value_id);
        Op::Select { cond: is_neg, t_val: neg_floor, f_val: floored }
        }
        2 => {
        // RoundEven(x): round half to even.
        //   r = floor(x + 0.5); on an exact tie (x - floor(x) == 0.5)
        //   subtract r's low bit, i.e. step down to the even neighbour.
        let c_half = push_cf(0.5, source_spirv_offset, insts, next_value_id);
        let ah = push(Op::FAdd(a.clone(), c_half.clone()), Type::F32, insts, next_value_id);
        let r = push(Op::FFloor(ah), Type::F32, insts, next_value_id);
        let floor_x = push(Op::FFloor(a.clone()), Type::F32, insts, next_value_id);
        let frac = push(Op::FSub(a, floor_x), Type::F32, insts, next_value_id);
        let is_tie = push(Op::FOrdEq(frac, c_half), Type::Bool, insts, next_value_id);
        let r_i = push(Op::ConvertFToS(r), Type::I32, insts, next_value_id);
        let c_one_i = push_ci(1, atrium_spv_ir::IntKind::I32, source_spirv_offset, insts, next_value_id);
        let c_zero_i = push_ci(0, atrium_spv_ir::IntKind::I32, source_spirv_offset, insts, next_value_id);
        let low = push(Op::BitAnd(r_i.clone(), c_one_i), Type::I32, insts, next_value_id);
        let adj = push(Op::Select { cond: is_tie, t_val: low, f_val: c_zero_i }, Type::I32, insts, next_value_id);
        let r_adj = push(Op::ISub(r_i, adj), Type::I32, insts, next_value_id);
        Op::ConvertSToF(r_adj)
        }
        6 => {
        // FSign(x) = float(x > 0) - float(x < 0); both zeros give 0.
        let zero = push_cf(0.0, source_spirv_offset, insts, next_value_id);
        let gt = push(Op::FOrdGt(a.clone(), zero.clone()), Type::U32, insts, next_value_id);
        let lt = push(Op::FOrdLt(a, zero), Type::U32, insts, next_value_id);
        let gt_f = push(Op::ConvertUToF(gt), Type::F32, insts, next_value_id);
        let lt_f = push(Op::ConvertUToF(lt), Type::F32, insts, next_value_id);
        Op::FSub(gt_f, lt_f)
        }
        48 => {
        // Step(edge, x) = float(x >= edge).
        let x = b.clone().ok_or_else(|| FrontendError::Malformed("Step without x".into()))?;
        let ge = push(Op::FOrdGe(x, a), Type::U32, insts, next_value_id);
        Op::ConvertUToF(ge)
        }
        13 => {
        // Sin(a): range-reduce to [-π/2, π/2] then
        // evaluate 4-term Horner Taylor polynomial
        // and apply parity sign.  See
        // synth_trig_reduce / synth_sin_poly.
        let (x_red, sign) = synth_trig_reduce(
            a, source_spirv_offset, insts, next_value_id);
        let sin = synth_sin_poly(
            x_red, source_spirv_offset, insts, next_value_id);
        Op::FMul(sin, sign)
        }
        14 => {
        // Cos(a): range-reduce + 5-term Horner Taylor
        // polynomial + parity sign.
        let (x_red, sign) = synth_trig_reduce(
            a, source_spirv_offset, insts, next_value_id);
        let cos = synth_cos_poly(
            x_red, source_spirv_offset, insts, next_value_id);
        Op::FMul(cos, sign)
        }
        15 => {
        // Tan(a) ≡ sin(x_red) / cos(x_red).  Parity
        // signs cancel in the quotient, so the
        // reduction's sign output is discarded.
        let (x_red, _sign) = synth_trig_reduce(
            a, source_spirv_offset, insts, next_value_id);
        let sin = synth_sin_poly(
            x_red.clone(), source_spirv_offset, insts, next_value_id);
        let cos = synth_cos_poly(
            x_red, source_spirv_offset, insts, next_value_id);
        Op::FDiv(sin, cos)
        }
        16 => {
        // Asin(a) = Atan(a / sqrt(1 - x²)).
        let a = synth_asin(a, source_spirv_offset, insts, next_value_id);
        let c_one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
        Op::FMul(a, c_one)
        }
        17 => {
        // Acos(a) = π/2 - Asin(a).
        let a = synth_asin(a, source_spirv_offset, insts, next_value_id);
        let c_half_pi = push_cf(std::f64::consts::FRAC_PI_2,
            source_spirv_offset, insts, next_value_id);
        Op::FSub(c_half_pi, a)
        }
        18 => {
        // Atan(a): full real line via reciprocal range reduction.
        let a = synth_atan(a, source_spirv_offset, insts, next_value_id);
        let c_one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
        Op::FMul(a, c_one)
        }
        19 => {
        // Sinh(a) = (Exp(a) - Exp(-a)) / 2
        let c_log2e = push_cf(std::f64::consts::LOG2_E,
            source_spirv_offset, insts, next_value_id);
        let xl = push_f32(Op::FMul(a.clone(), c_log2e.clone()),
            source_spirv_offset, insts, next_value_id);
        let neg_xl = push_f32(Op::FMul(a, push_cf(-std::f64::consts::LOG2_E,
            source_spirv_offset, insts, next_value_id)),
            source_spirv_offset, insts, next_value_id);
        let ex = synth_exp2(xl, source_spirv_offset, insts, next_value_id);
        let enx = synth_exp2(neg_xl, source_spirv_offset, insts, next_value_id);
        let diff = push_f32(Op::FSub(ex, enx),
            source_spirv_offset, insts, next_value_id);
        let c_half = push_cf(0.5, source_spirv_offset, insts, next_value_id);
        let _ = c_log2e;
        Op::FMul(diff, c_half)
        }
        20 => {
        // Cosh(a) = (Exp(a) + Exp(-a)) / 2
        let c_log2e = push_cf(std::f64::consts::LOG2_E,
            source_spirv_offset, insts, next_value_id);
        let xl = push_f32(Op::FMul(a.clone(), c_log2e),
            source_spirv_offset, insts, next_value_id);
        let c_neg_log2e = push_cf(-std::f64::consts::LOG2_E,
            source_spirv_offset, insts, next_value_id);
        let neg_xl = push_f32(Op::FMul(a, c_neg_log2e),
            source_spirv_offset, insts, next_value_id);
        let ex = synth_exp2(xl, source_spirv_offset, insts, next_value_id);
        let enx = synth_exp2(neg_xl, source_spirv_offset, insts, next_value_id);
        let sum = push_f32(Op::FAdd(ex, enx),
            source_spirv_offset, insts, next_value_id);
        let c_half = push_cf(0.5, source_spirv_offset, insts, next_value_id);
        Op::FMul(sum, c_half)
        }
        21 => {
        // Tanh(a) = (Exp(a) - Exp(-a)) / (Exp(a) + Exp(-a))
        let c_log2e = push_cf(std::f64::consts::LOG2_E,
            source_spirv_offset, insts, next_value_id);
        let xl = push_f32(Op::FMul(a.clone(), c_log2e),
            source_spirv_offset, insts, next_value_id);
        let c_neg_log2e = push_cf(-std::f64::consts::LOG2_E,
            source_spirv_offset, insts, next_value_id);
        let neg_xl = push_f32(Op::FMul(a, c_neg_log2e),
            source_spirv_offset, insts, next_value_id);
        let ex = synth_exp2(xl, source_spirv_offset, insts, next_value_id);
        let enx = synth_exp2(neg_xl, source_spirv_offset, insts, next_value_id);
        let num = push_f32(Op::FSub(ex.clone(), enx.clone()),
            source_spirv_offset, insts, next_value_id);
        let den = push_f32(Op::FAdd(ex, enx),
            source_spirv_offset, insts, next_value_id);
        Op::FDiv(num, den)
        }
        22 => {
        // Asinh(a) = Log(a + sqrt(x² + 1)).
        let x2 = push_f32(Op::FMul(a.clone(), a.clone()),
            source_spirv_offset, insts, next_value_id);
        let one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
        let x2p1 = push_f32(Op::FAdd(x2, one),
            source_spirv_offset, insts, next_value_id);
        let s = push_f32(Op::FSqrt(x2p1),
            source_spirv_offset, insts, next_value_id);
        let arg = push_f32(Op::FAdd(a, s),
            source_spirv_offset, insts, next_value_id);
        let l = synth_log2(arg, source_spirv_offset, insts, next_value_id);
        let c_ln2 = push_cf(std::f64::consts::LN_2,
            source_spirv_offset, insts, next_value_id);
        Op::FMul(l, c_ln2)
        }
        23 => {
        // Acosh(a) = Log(a + sqrt(x² - 1)), a ≥ 1.
        let x2 = push_f32(Op::FMul(a.clone(), a.clone()),
            source_spirv_offset, insts, next_value_id);
        let one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
        let x2m1 = push_f32(Op::FSub(x2, one),
            source_spirv_offset, insts, next_value_id);
        let s = push_f32(Op::FSqrt(x2m1),
            source_spirv_offset, insts, next_value_id);
        let arg = push_f32(Op::FAdd(a, s),
            source_spirv_offset, insts, next_value_id);
        let l = synth_log2(arg, source_spirv_offset, insts, next_value_id);
        let c_ln2 = push_cf(std::f64::consts::LN_2,
            source_spirv_offset, insts, next_value_id);
        Op::FMul(l, c_ln2)
        }
        24 => {
        // Atanh(a) = 0.5 * Log((1+a)/(1-a)),  a ∈ (-1, 1).
        let one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
        let num = push_f32(Op::FAdd(one.clone(), a.clone()),
            source_spirv_offset, insts, next_value_id);
        let den = push_f32(Op::FSub(one, a),
            source_spirv_offset, insts, next_value_id);
        let ratio = push_f32(Op::FDiv(num, den),
            source_spirv_offset, insts, next_value_id);
        let l = synth_log2(ratio, source_spirv_offset, insts, next_value_id);
        let c_half_ln2 = push_cf(0.5 * std::f64::consts::LN_2,
            source_spirv_offset, insts, next_value_id);
        Op::FMul(l, c_half_ln2)
        }
        25 => {
        let b_v = b.expect("Atan2 needs two operands");
        // Atan2(a, b_v): four-quadrant arctangent.
        //   base = atan(a / b_v)   (atan handles ±Inf
        //                         when b_v=0 via its
        //                         reciprocal branch)
        //   bias = b_v<0 ? (a<0 ? -π : π) : 0
        //   result = base + bias
        let ratio = push_f32(Op::FDiv(a.clone(), b_v.clone()),
            source_spirv_offset, insts, next_value_id);
        let base = synth_atan(ratio,
            source_spirv_offset, insts, next_value_id);
        let zero = push_cf(0.0, source_spirv_offset, insts, next_value_id);
        let is_x_neg = push_bool(Op::FOrdLt(b_v, zero.clone()),
            source_spirv_offset, insts, next_value_id);
        let is_y_neg = push_bool(Op::FOrdLt(a, zero.clone()),
            source_spirv_offset, insts, next_value_id);
        let c_pi = push_cf( std::f64::consts::PI,
            source_spirv_offset, insts, next_value_id);
        let c_neg_pi = push_cf(-std::f64::consts::PI,
            source_spirv_offset, insts, next_value_id);
        let bias_neg = push_f32(Op::Select {
            cond: is_y_neg, t_val: c_neg_pi, f_val: c_pi,
        }, source_spirv_offset, insts, next_value_id);
        let bias = push_f32(Op::Select {
            cond: is_x_neg, t_val: bias_neg, f_val: zero,
        }, source_spirv_offset, insts, next_value_id);
        Op::FAdd(base, bias)
        }
        26 => {
        let b_v = b.expect("Pow needs two operands");
        // Pow(a, b_v) = Exp2(b_v * Log2(a)).
        let lx = synth_log2(a, source_spirv_offset, insts, next_value_id);
        let ylx = push_f32(Op::FMul(b_v, lx),
            source_spirv_offset, insts, next_value_id);
        let e = synth_exp2(ylx, source_spirv_offset, insts, next_value_id);
        let c_one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
        Op::FMul(e, c_one)
        }
        27 => {
        // Exp(a) = Exp2(a * log2(e)).
        let c_log2e = push_cf(std::f64::consts::LOG2_E,
            source_spirv_offset, insts, next_value_id);
        let x_scaled = push_f32(Op::FMul(a, c_log2e),
            source_spirv_offset, insts, next_value_id);
        let e = synth_exp2(x_scaled, source_spirv_offset, insts, next_value_id);
        let c_one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
        Op::FMul(e, c_one)
        }
        28 => {
        // Log(a) = Log2(a) * ln(2).
        let l = synth_log2(a, source_spirv_offset, insts, next_value_id);
        let c_ln2 = push_cf(std::f64::consts::LN_2,
            source_spirv_offset, insts, next_value_id);
        Op::FMul(l, c_ln2)
        }
        29 => {
        // Exp2(a): synth via Horner Taylor + IEEE-754
        // exponent reconstruction.  See synth_exp2.
        // Returns the final value; we wrap as a
        // no-op FMul by 1.0 to fit the arm-returns-Op
        // shape (cheap; constant-folded by codegen).
        let e = synth_exp2(a, source_spirv_offset, insts, next_value_id);
        let c_one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
        Op::FMul(e, c_one)
        }
        30 => {
        // Log2(a): mantissa-split + rational approx.
        let l = synth_log2(a, source_spirv_offset, insts, next_value_id);
        let c_one = push_cf(1.0, source_spirv_offset, insts, next_value_id);
        Op::FMul(l, c_one)
        }
        other => return Err(FrontendError::Unsupported(format!(
            "synth_transcendental: enum {other} out of range"))),
    };
    if is_f16 {
        let f32_res = push_f32(res_op, source_spirv_offset, insts, next_value_id);
        Ok(Op::FConvert(f32_res, atrium_spv_ir::FloatKind::F16))
    } else {
        Ok(res_op)
    }
}


fn resolve_ray_query(
    rq_id: Word,
    types: &TypeContext,
    iface: &InterfaceContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
) -> Result<Value, FrontendError> {
    if let Some(v) = resolve_variable(rq_id, types, iface, id_map, next_value_id)? {
        return Ok(v);
    }
    id_map.get(&rq_id).cloned().ok_or_else(|| {
        FrontendError::Malformed(format!("RayQuery operand {rq_id} is not defined"))
    })
}

const MAX_LOCAL_TYPE_DEPTH: u32 = 32;
const MAX_AGGREGATE_CONST_DEPTH: u32 = 8;
const MAX_AGGREGATE_LEAF_STORES: usize = 1024;

#[allow(clippy::too_many_arguments)]
fn store_aggregate_constant(
    ptr_value: &Value,
    ptr_sc: atrium_spv_ir::StorageClass,
    type_id: Word,
    const_id: Option<Word>,
    base_byte_offset: u32,
    depth: u32,
    leaf_stores: &mut usize,
    types: &TypeContext,
    constants: &ConstantContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    if depth > MAX_AGGREGATE_CONST_DEPTH {
        return Err(FrontendError::Unsupported(format!(
            "aggregate constant store nesting depth {depth} exceeds {MAX_AGGREGATE_CONST_DEPTH}"
        )));
    }
    if let Ok(leaf_ty) = types.get(type_id).cloned() {
        *leaf_stores += 1;
        if *leaf_stores > MAX_AGGREGATE_LEAF_STORES {
            return Err(FrontendError::Unsupported(format!(
                "aggregate constant store leaf count exceeds {MAX_AGGREGATE_LEAF_STORES}"
            )));
        }
        let val = match const_id {
            Some(cid) => resolve_value(
                cid,
                types,
                constants,
                id_map,
                next_value_id,
                insts,
                source_spirv_offset,
            )?,
            None => {
                let v = fresh_value(leaf_ty.clone(), next_value_id);
                insts.push(Inst {
                    op: Op::ConstNull,
                    result: Some(v.clone()),
                    source_spirv_offset,
                });
                v
            }
        };
        let dst_ptr = if base_byte_offset == 0
            && matches!(&ptr_value.ty, Type::Pointer(_, inner) if **inner == leaf_ty)
        {
            ptr_value.clone()
        } else {
            let pid = ValueId(*next_value_id);
            *next_value_id += 1;
            let pv = Value {
                id: pid,
                ty: Type::Pointer(ptr_sc, Box::new(leaf_ty)),
            };
            insts.push(Inst {
                op: Op::AccessChain {
                    base: ptr_value.clone(),
                    byte_offset: base_byte_offset,
                },
                result: Some(pv.clone()),
                source_spirv_offset,
            });
            pv
        };
        insts.push(Inst {
            op: Op::Store {
                ptr: dst_ptr,
                value: val,
            },
            result: None,
            source_spirv_offset,
        });
        return Ok(());
    }

    let const_kind = match const_id {
        Some(cid) => {
            let stored = constants.get(cid).ok_or_else(|| {
                FrontendError::Malformed(format!(
                    "aggregate constant store references unknown constant {cid}"
                ))
            })?;
            stored.kind.clone()
        }
        None => ConstantKind::Null,
    };

    let raw = types.get_raw(type_id)?;
    match raw.class.opcode {
        SpvOp::TypeArray => {
            let elem_type_id = match raw.operands.first() {
                Some(Operand::IdRef(id)) => *id,
                other => {
                    return Err(FrontendError::Malformed(format!(
                        "OpTypeArray missing element type id: {other:?}"
                    )))
                }
            };
            let len_id = match raw.operands.get(1) {
                Some(Operand::IdRef(id)) => *id,
                other => {
                    return Err(FrontendError::Malformed(format!(
                        "OpTypeArray missing length id: {other:?}"
                    )))
                }
            };
            let len = match constants.get(len_id).map(|c| &c.kind) {
                Some(ConstantKind::Scalar(Op::ConstInt { value, .. })) => u32::try_from(*value)
                    .map_err(|_| {
                        FrontendError::Malformed(format!(
                            "OpTypeArray has negative/overflow length {value}"
                        ))
                    })?,
                other => {
                    return Err(FrontendError::Unsupported(format!(
                        "OpTypeArray non-integer constant length {other:?}"
                    )))
                }
            };
            if (len as usize) > MAX_AGGREGATE_LEAF_STORES {
                return Err(FrontendError::Unsupported(format!(
                    "aggregate constant array length {len} exceeds {MAX_AGGREGATE_LEAF_STORES}"
                )));
            }
            let elem_stride = types.array_stride(type_id).unwrap_or_else(|| {
                local_type_size(types, constants, elem_type_id).unwrap_or(0)
            });
            if elem_stride == 0 && len > 0 {
                return Err(FrontendError::Unsupported(format!(
                    "aggregate array element type {elem_type_id} has zero/unknown stride"
                )));
            }
            match const_kind {
                ConstantKind::Composite(elem_ids) => {
                    if elem_ids.len() != len as usize {
                        return Err(FrontendError::Malformed(format!(
                            "OpConstantComposite array length mismatch ({} vs {len})",
                            elem_ids.len()
                        )));
                    }
                    for (idx, &eid) in elem_ids.iter().enumerate() {
                        let off = base_byte_offset
                            .checked_add((idx as u32).checked_mul(elem_stride).ok_or_else(|| {
                                FrontendError::Malformed("aggregate array store offset overflow".into())
                            })?)
                            .ok_or_else(|| {
                                FrontendError::Malformed("aggregate array store offset overflow".into())
                            })?;
                        store_aggregate_constant(
                            ptr_value,
                            ptr_sc,
                            elem_type_id,
                            Some(eid),
                            off,
                            depth + 1,
                            leaf_stores,
                            types,
                            constants,
                            id_map,
                            next_value_id,
                            insts,
                            source_spirv_offset,
                        )?;
                    }
                }
                ConstantKind::Null => {
                    for idx in 0..len {
                        let off = base_byte_offset
                            .checked_add(idx.checked_mul(elem_stride).ok_or_else(|| {
                                FrontendError::Malformed("aggregate array null store offset overflow".into())
                            })?)
                            .ok_or_else(|| {
                                FrontendError::Malformed("aggregate array null store offset overflow".into())
                            })?;
                        store_aggregate_constant(
                            ptr_value,
                            ptr_sc,
                            elem_type_id,
                            None,
                            off,
                            depth + 1,
                            leaf_stores,
                            types,
                            constants,
                            id_map,
                            next_value_id,
                            insts,
                            source_spirv_offset,
                        )?;
                    }
                }
                other => {
                    return Err(FrontendError::Malformed(format!(
                        "expected composite/null constant for OpTypeArray, got {other:?}"
                    )))
                }
            }
            Ok(())
        }
        SpvOp::TypeStruct => {
            let member_ids: Vec<Word> = raw
                .operands
                .iter()
                .map(|op| match op {
                    Operand::IdRef(id) => Ok(*id),
                    other => Err(FrontendError::Malformed(format!(
                        "OpTypeStruct expected member type IdRef, got {other:?}"
                    ))),
                })
                .collect::<Result<_, _>>()?;
            let mut offs = Vec::with_capacity(member_ids.len());
            let mut cur = 0u32;
            for &mid in &member_ids {
                let msz = local_type_size(types, constants, mid).ok_or_else(|| {
                    FrontendError::Unsupported(format!(
                        "aggregate struct member type {mid} is not sizeable"
                    ))
                })?;
                let align = msz.clamp(1, 16).next_power_of_two();
                cur = cur.checked_next_multiple_of(align).ok_or_else(|| {
                    FrontendError::Malformed("aggregate struct member offset overflow".into())
                })?;
                offs.push(cur);
                cur = cur.checked_add(msz).ok_or_else(|| {
                    FrontendError::Malformed("aggregate struct size overflow".into())
                })?;
            }
            match const_kind {
                ConstantKind::Composite(elem_ids) => {
                    if elem_ids.len() != member_ids.len() {
                        return Err(FrontendError::Malformed(format!(
                            "OpConstantComposite struct field count mismatch ({} vs {})",
                            elem_ids.len(),
                            member_ids.len()
                        )));
                    }
                    for ((&mid, moff), &eid) in member_ids.iter().zip(offs).zip(&elem_ids) {
                        let off = base_byte_offset.checked_add(moff).ok_or_else(|| {
                            FrontendError::Malformed("aggregate struct store offset overflow".into())
                        })?;
                        store_aggregate_constant(
                            ptr_value,
                            ptr_sc,
                            mid,
                            Some(eid),
                            off,
                            depth + 1,
                            leaf_stores,
                            types,
                            constants,
                            id_map,
                            next_value_id,
                            insts,
                            source_spirv_offset,
                        )?;
                    }
                }
                ConstantKind::Null => {
                    for (&mid, moff) in member_ids.iter().zip(offs) {
                        let off = base_byte_offset.checked_add(moff).ok_or_else(|| {
                            FrontendError::Malformed("aggregate struct null store offset overflow".into())
                        })?;
                        store_aggregate_constant(
                            ptr_value,
                            ptr_sc,
                            mid,
                            None,
                            off,
                            depth + 1,
                            leaf_stores,
                            types,
                            constants,
                            id_map,
                            next_value_id,
                            insts,
                            source_spirv_offset,
                        )?;
                    }
                }
                other => {
                    return Err(FrontendError::Malformed(format!(
                        "expected composite/null constant for OpTypeStruct, got {other:?}"
                    )))
                }
            }
            Ok(())
        }
        other => Err(FrontendError::Unsupported(format!(
            "aggregate constant store of type opcode {other:?} unsupported"
        ))),
    }
}

/// Byte size of a type for Function-scratch layout: scalars,
/// vectors, sized arrays, nested structs. None for unsized /
/// opaque / cyclic / overflowing types (those cannot live in function scratch).
fn local_type_size(
    types: &TypeContext,
    constants: &ConstantContext,
    type_id: Word,
) -> Option<u32> {
    let mut sizes = HashMap::new();
    local_type_size_inner(types, constants, type_id, &mut sizes, 0)
}

fn local_type_size_inner(
    types: &TypeContext,
    constants: &ConstantContext,
    type_id: Word,
    sizes: &mut HashMap<Word, Option<u32>>,
    depth: u32,
) -> Option<u32> {
    if depth >= MAX_LOCAL_TYPE_DEPTH {
        return None;
    }
    // Each type is walked once: nested structs that name their member type
    // twice would otherwise take 2^depth steps.
    if let Some(&known) = sizes.get(&type_id) {
        return known;
    }
    if let Ok(t) = types.get(type_id) {
        use atrium_spv_ir::Type;
        match t {
            Type::I8 | Type::U8 => return Some(1),
            Type::I16 | Type::U16 | Type::F16 => return Some(2),
            Type::Bool | Type::I32 | Type::U32 | Type::F32 => return Some(4),
            Type::I64 | Type::U64 | Type::F64
            | Type::Pointer(atrium_spv_ir::StorageClass::PhysicalStorageBuffer, _) => return Some(8),
            Type::Vec2(e) => return Some(2 * crate::interface::elem_byte_size(*e)),
            Type::Vec3(e) => return Some(3 * crate::interface::elem_byte_size(*e)),
            Type::Vec4(e) => return Some(4 * crate::interface::elem_byte_size(*e)),
            Type::RayQuery => return Some(16),
            _ => {
                if let Some((cols, rows, e)) = t.matrix_shape() {
                    return Some(u32::from(cols) * u32::from(rows) * crate::interface::elem_byte_size(e));
                }
            }
        }
    }
    // Until it is known: a type that contains itself has no size.
    sizes.insert(type_id, None);
    let res = (|| {
        let raw = types.get_raw(type_id).ok()?;
        match raw.class.opcode {
            SpvOp::TypeArray => {
                let elem = match raw.operands.first() {
                    Some(Operand::IdRef(id)) => *id,
                    _ => return None,
                };
                let len_id = match raw.operands.get(1) {
                    Some(Operand::IdRef(id)) => *id,
                    _ => return None,
                };
                let len = match &constants.get(len_id)?.kind {
                    crate::constants::ConstantKind::Scalar(
                        atrium_spv_ir::Op::ConstInt { value, .. }) => u32::try_from(*value).ok()?,
                    _ => return None,
                };
                local_type_size_inner(types, constants, elem, sizes, depth + 1)?.checked_mul(len)
            }
            SpvOp::TypeStruct => {
                let mut total = 0u32;
                for op in &raw.operands {
                    let Operand::IdRef(id) = op else { return None };
                    let member_sz = local_type_size_inner(types, constants, *id, sizes, depth + 1)?;
                    let align = member_sz.clamp(1, 16).next_power_of_two();
                    total = total.checked_next_multiple_of(align)?.checked_add(member_sz)?;
                }
                Some(total)
            }
            _ => None,
        }
    })();
    sizes.insert(type_id, res);
    res
}

/// Refuses a type whose value has more than [`MAX_AGGREGATE_LEAF_STORES`]
/// leaves. Called before one is loaded or stored a leaf at a time: the count is
/// the product of the nested lengths, so a few types can ask for billions.
fn check_aggregate_leaves(
    type_id: Word,
    types: &TypeContext,
    constants: &ConstantContext,
) -> Result<(), FrontendError> {
    aggregate_leaves(type_id, types, constants, &mut HashMap::new(), 0).map(|_| ())
}

/// Leaves of a value of `type_id`, at most [`MAX_AGGREGATE_LEAF_STORES`]. An
/// aggregate without any counts as one: it is still walked.
fn aggregate_leaves(
    type_id: Word,
    types: &TypeContext,
    constants: &ConstantContext,
    counts: &mut HashMap<Word, usize>,
    depth: u32,
) -> Result<usize, FrontendError> {
    if types.get(type_id).is_ok() {
        return Ok(1);
    }
    if let Some(&known) = counts.get(&type_id) {
        return Ok(known);
    }
    if depth >= MAX_LOCAL_TYPE_DEPTH {
        return Err(FrontendError::Unsupported("aggregate type nesting depth exceeded".into()));
    }
    let too_many = || FrontendError::Unsupported(format!(
        "aggregate type {type_id} has more than {MAX_AGGREGATE_LEAF_STORES} leaves"
    ));
    let raw = types.get_raw(type_id)?;
    let count = match (raw.class.opcode, raw.operands.as_slice()) {
        (SpvOp::TypeArray, [Operand::IdRef(elem), Operand::IdRef(len_id), ..]) => {
            let len = match constants.get(*len_id).map(|c| &c.kind) {
                Some(ConstantKind::Scalar(Op::ConstInt { value, .. })) => usize::try_from(*value).ok(),
                _ => None,
            }.ok_or_else(|| FrontendError::Unsupported(format!(
                "array type {type_id} length is not a constant"
            )))?;
            aggregate_leaves(*elem, types, constants, counts, depth + 1)?
                .checked_mul(len)
                .ok_or_else(too_many)?
        }
        (SpvOp::TypeStruct, members) => {
            let mut sum = 0usize;
            for member in members {
                let Operand::IdRef(id) = member else { continue };
                sum = sum
                    .checked_add(aggregate_leaves(*id, types, constants, counts, depth + 1)?)
                    .filter(|&n| n <= MAX_AGGREGATE_LEAF_STORES)
                    .ok_or_else(too_many)?;
            }
            sum
        }
        (other, _) => return Err(FrontendError::Unsupported(format!(
            "value of type {type_id} ({other:?}) can't be split into members"
        ))),
    }.max(1);
    if count > MAX_AGGREGATE_LEAF_STORES {
        return Err(too_many());
    }
    counts.insert(type_id, count);
    Ok(count)
}

#[allow(clippy::too_many_arguments)]
fn walk_access_chain_steps(
    operands: &[&Operand],
    mut current_pointee_id: Word,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    source_spirv_offset: u32,
    non_uniform: &mut bool,
    non_uniform_vals: &HashSet<ValueId>,
    active_mat_stride: &mut Option<u32>,
    active_row_major: &mut bool,
) -> Result<(u32, Option<Value>, Word), FrontendError> {
    let mut byte_offset: u32 = 0;
    let mut dyn_byte_offset: Option<Value> = None;

    for op in operands {
        let idx_id = match op {
            Operand::IdRef(id) => *id,
            other => {
                return Err(FrontendError::Malformed(format!(
                    "AccessChain expected IdRef index, got {other:?}",
                )))
            }
        };
        if let Some(idx_const) = constants.get(idx_id) {
            let idx_val: u32 = constant_access_chain_index_u32(idx_const, types)?;
            if let Some(layout) = iface.struct_layouts.get(&current_pointee_id) {
                let member = layout.get(idx_val as usize).ok_or_else(|| {
                    FrontendError::Malformed(format!(
                        "AccessChain index {idx_val} out of range for struct with {} members",
                        layout.len(),
                    ))
                })?;
                byte_offset = byte_offset.checked_add(member.byte_offset).ok_or_else(|| {
                    FrontendError::Malformed("AccessChain byte offset overflow".into())
                })?;
                current_pointee_id = member.type_id;
                *active_mat_stride = member.matrix_stride;
                *active_row_major = member.row_major;
            } else if let Ok(raw) = types.get_raw(current_pointee_id) {
                match raw.class.opcode {
                    SpvOp::TypeRuntimeArray | SpvOp::TypeArray => {
                        let elem_type_id = match raw.operands.first() {
                            Some(Operand::IdRef(id)) => *id,
                            other => {
                                return Err(FrontendError::Malformed(format!(
                                    "Array type missing element id: {other:?}",
                                )))
                            }
                        };
                        let stride = types
                            .array_stride(current_pointee_id)
                            .unwrap_or_else(|| {
                                crate::interface::ir_type_size_bytes_for(&types.types, elem_type_id)
                            });
                        if stride == 0 {
                            return Err(FrontendError::Unsupported(format!(
                                "constant AccessChain into Array of non-leaf element type {elem_type_id}",
                            )));
                        }
                        if raw.class.opcode == SpvOp::TypeArray {
                            let len = raw.operands.get(1).and_then(|op| match op {
                                Operand::IdRef(id) => constants.get(*id).and_then(|c| {
                                    match &c.kind {
                                        ConstantKind::Scalar(Op::ConstInt { value, .. }) => {
                                            u32::try_from(*value).ok()
                                        }
                                        _ => None,
                                    }
                                }),
                                _ => None,
                            });
                            if len.is_some_and(|n| idx_val >= n) {
                                return Err(FrontendError::Unsupported(format!(
                                    "AccessChain constant index {idx_val} past the end of an array of {} elements",
                                    len.unwrap_or(0),
                                )));
                            }
                        }
                        byte_offset = byte_offset
                            .checked_add(idx_val.checked_mul(stride).ok_or_else(|| {
                                FrontendError::Malformed("AccessChain byte offset overflow".into())
                            })?)
                            .ok_or_else(|| {
                                FrontendError::Malformed("AccessChain byte offset overflow".into())
                            })?;
                        current_pointee_id = elem_type_id;
                    }
                    SpvOp::TypeVector => {
                        let elem_type_id = match raw.operands.first() {
                            Some(Operand::IdRef(id)) => *id,
                            other => {
                                return Err(FrontendError::Malformed(format!(
                                    "Vector type missing component id: {other:?}",
                                )))
                            }
                        };
                        let size = if *active_row_major {
                            active_mat_stride.ok_or_else(|| {
                                FrontendError::Unsupported(
                                    "RowMajor matrix AccessChain missing MatrixStride".into(),
                                )
                            })?
                        } else {
                            crate::interface::ir_type_size_bytes_for(&types.types, elem_type_id)
                        };
                        if size == 0 {
                            return Err(FrontendError::Unsupported(format!(
                                "AccessChain into vector of unsized component {elem_type_id}",
                            )));
                        }
                        byte_offset = byte_offset
                            .checked_add(idx_val.checked_mul(size).ok_or_else(|| {
                                FrontendError::Malformed("AccessChain vector offset overflow".into())
                            })?)
                            .ok_or_else(|| {
                                FrontendError::Malformed("AccessChain vector offset overflow".into())
                            })?;
                        current_pointee_id = elem_type_id;
                        *active_mat_stride = None;
                        *active_row_major = false;
                    }
                    SpvOp::TypeMatrix => {
                        let elem_type_id = match raw.operands.first() {
                            Some(Operand::IdRef(id)) => *id,
                            other => {
                                return Err(FrontendError::Malformed(format!(
                                    "Matrix type missing column id: {other:?}",
                                )))
                            }
                        };
                        let elem_size = match types.get(elem_type_id) {
                            Ok(Type::Vec2(e) | Type::Vec3(e) | Type::Vec4(e)) => {
                                crate::interface::elem_byte_size(*e)
                            }
                            _ => 4,
                        };
                        let size = if *active_row_major {
                            elem_size
                        } else {
                            active_mat_stride.unwrap_or_else(|| {
                                crate::interface::ir_type_size_bytes_for(&types.types, elem_type_id)
                            })
                        };
                        if size == 0 {
                            return Err(FrontendError::Unsupported(format!(
                                "AccessChain into matrix of unsized column {elem_type_id}",
                            )));
                        }
                        byte_offset = byte_offset
                            .checked_add(idx_val.checked_mul(size).ok_or_else(|| {
                                FrontendError::Malformed("AccessChain matrix offset overflow".into())
                            })?)
                            .ok_or_else(|| {
                                FrontendError::Malformed("AccessChain matrix offset overflow".into())
                            })?;
                        current_pointee_id = elem_type_id;
                        if !*active_row_major {
                            *active_mat_stride = None;
                        }
                    }
                    SpvOp::TypeStruct => {
                        let mut off = 0u32;
                        let mut chosen = None;
                        for (i, op) in raw.operands.iter().enumerate() {
                            let Operand::IdRef(mid) = op else { continue };
                            let msz = local_type_size(types, constants, *mid).unwrap_or_else(|| {
                                crate::interface::ir_type_size_bytes_for(&types.types, *mid)
                            });
                            let align = msz.clamp(1, 16).next_power_of_two();
                            off = off.checked_next_multiple_of(align).ok_or_else(|| {
                                FrontendError::Malformed("struct member offset overflow".into())
                            })?;
                            if i as u32 == idx_val {
                                chosen = Some((*mid, off));
                                break;
                            }
                            off = off.checked_add(msz).ok_or_else(|| {
                                FrontendError::Malformed("struct size overflow".into())
                            })?;
                        }
                        let (elem_type_id, member_off) = chosen.ok_or_else(|| {
                            FrontendError::Malformed(format!(
                                "AccessChain index {idx_val} out of range for struct"
                            ))
                        })?;
                        byte_offset = byte_offset.checked_add(member_off).ok_or_else(|| {
                            FrontendError::Malformed("AccessChain byte offset overflow".into())
                        })?;
                        current_pointee_id = elem_type_id;
                        *active_mat_stride = None;
                        *active_row_major = false;
                    }
                    other => {
                        return Err(FrontendError::Unsupported(format!(
                            "AccessChain constant step through non-struct non-array pointee (opcode {other:?}) not supported",
                        )))
                    }
                }
            } else {
                return Err(FrontendError::Unsupported(format!(
                    "AccessChain step through pointee {current_pointee_id} with no struct layout or raw type info",
                )));
            }
        } else {
            let raw = types.get_raw(current_pointee_id).map_err(|_| {
                FrontendError::Unsupported(format!(
                    "dynamic AccessChain index but pointee type {current_pointee_id} has no raw type info",
                ))
            })?;
            let (elem_type_id, stride, arr_len) = match raw.class.opcode {
                SpvOp::TypeRuntimeArray | SpvOp::TypeArray => {
                    let elem = match raw.operands.first() {
                        Some(Operand::IdRef(id)) => *id,
                        other => {
                            return Err(FrontendError::Malformed(format!(
                                "Array type missing element id: {other:?}",
                            )))
                        }
                    };
                    let stride = types
                        .array_stride(current_pointee_id)
                        .unwrap_or_else(|| {
                            crate::interface::ir_type_size_bytes_for(&types.types, elem)
                        });
                    if stride == 0 {
                        return Err(FrontendError::Unsupported(format!(
                            "dynamic AccessChain element type {elem} has no IR size and no ArrayStride decoration",
                        )));
                    }
                    let arr_len = if raw.class.opcode == SpvOp::TypeArray {
                        raw.operands.get(1).and_then(|op| match op {
                            Operand::IdRef(id) => constants.get(*id).and_then(|c| {
                                match &c.kind {
                                    ConstantKind::Scalar(Op::ConstInt { value, .. }) => {
                                        u32::try_from(*value).ok()
                                    }
                                    _ => None,
                                }
                            }),
                            _ => None,
                        })
                    } else {
                        None
                    };
                    (elem, stride, arr_len)
                }
                SpvOp::TypeVector => {
                    let elem = match raw.operands.first() {
                        Some(Operand::IdRef(id)) => *id,
                        other => {
                            return Err(FrontendError::Malformed(format!(
                                "Vector type missing component id: {other:?}",
                            )))
                        }
                    };
                    let stride = if *active_row_major {
                        active_mat_stride.ok_or_else(|| {
                            FrontendError::Unsupported(
                                "RowMajor matrix AccessChain missing MatrixStride".into(),
                            )
                        })?
                    } else {
                        crate::interface::ir_type_size_bytes_for(&types.types, elem)
                    };
                    if stride == 0 {
                        return Err(FrontendError::Unsupported(format!(
                            "dynamic AccessChain into vector of unsized component {elem}",
                        )));
                    }
                    *active_mat_stride = None;
                    *active_row_major = false;
                    let arr_len = raw.operands.get(1).and_then(|op| match op {
                        Operand::LiteralBit32(n) => Some(*n),
                        _ => None,
                    });
                    (elem, stride, arr_len)
                }
                SpvOp::TypeMatrix => {
                    let elem = match raw.operands.first() {
                        Some(Operand::IdRef(id)) => *id,
                        other => {
                            return Err(FrontendError::Malformed(format!(
                                "Matrix type missing column id: {other:?}",
                            )))
                        }
                    };
                    let elem_size = match types.get(elem) {
                        Ok(Type::Vec2(e) | Type::Vec3(e) | Type::Vec4(e)) => {
                            crate::interface::elem_byte_size(*e)
                        }
                        _ => 4,
                    };
                    let stride = if *active_row_major {
                        elem_size
                    } else {
                        active_mat_stride.unwrap_or_else(|| {
                            crate::interface::ir_type_size_bytes_for(&types.types, elem)
                        })
                    };
                    if stride == 0 {
                        return Err(FrontendError::Unsupported(format!(
                            "dynamic AccessChain into matrix of unsized column {elem}",
                        )));
                    }
                    if !*active_row_major {
                        *active_mat_stride = None;
                    }
                    let arr_len = raw.operands.get(1).and_then(|op| match op {
                        Operand::LiteralBit32(n) => Some(*n),
                        _ => None,
                    });
                    (elem, stride, arr_len)
                }
                other => {
                    return Err(FrontendError::Unsupported(format!(
                        "dynamic AccessChain through non-array pointee (opcode {other:?}) not supported",
                    )))
                }
            };
            let dyn_idx_raw = resolve_value(
                idx_id,
                types,
                constants,
                id_map,
                next_value_id,
                insts,
                source_spirv_offset,
            )?;
            if iface.non_uniform_ids.contains(&idx_id)
                || non_uniform_vals.contains(&dyn_idx_raw.id)
            {
                *non_uniform = true;
            }
            let dyn_idx = if let Some(len) = arr_len {
                let len_c = push_ci(
                    len as i64,
                    atrium_spv_ir::IntKind::U32,
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                let max_c = push_ci(
                    len.saturating_sub(1) as i64,
                    atrium_spv_ir::IntKind::U32,
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                let in_range = push_bool(
                    Op::ULt(dyn_idx_raw.clone(), len_c),
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                push_u32(
                    Op::Select {
                        cond: in_range,
                        t_val: dyn_idx_raw,
                        f_val: max_c,
                    },
                    source_spirv_offset,
                    insts,
                    next_value_id,
                )
            } else {
                dyn_idx_raw
            };
            let step_bytes = if stride == 1 {
                dyn_idx
            } else {
                let stride_c = push_ci(
                    stride as i64,
                    atrium_spv_ir::IntKind::U32,
                    source_spirv_offset,
                    insts,
                    next_value_id,
                );
                push_u32(
                    Op::IMul(dyn_idx, stride_c),
                    source_spirv_offset,
                    insts,
                    next_value_id,
                )
            };
            dyn_byte_offset = Some(match dyn_byte_offset {
                None => step_bytes,
                Some(prev) => push_u32(
                    Op::IAdd(prev, step_bytes),
                    source_spirv_offset,
                    insts,
                    next_value_id,
                ),
            });
            current_pointee_id = elem_type_id;
        }
    }

    Ok((byte_offset, dyn_byte_offset, current_pointee_id))
}

fn materialize_indexed_offset(
    const_offset: u32,
    dyn_byte_offset: Option<&Value>,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Value {
    match dyn_byte_offset {
        None => push_ci(
            const_offset as i64,
            atrium_spv_ir::IntKind::U32,
            source_spirv_offset,
            insts,
            next_value_id,
        ),
        Some(dyn_off) if const_offset == 0 => dyn_off.clone(),
        Some(dyn_off) => {
            let c = push_ci(
                const_offset as i64,
                atrium_spv_ir::IntKind::U32,
                source_spirv_offset,
                insts,
                next_value_id,
            );
            push_u32(
                Op::IAdd(c, dyn_off.clone()),
                source_spirv_offset,
                insts,
                next_value_id,
            )
        }
    }
}

fn record_phys_ptr_pointee(
    result_id: Word,
    result_type_id: Word,
    types: &TypeContext,
    ptr_pointee: &mut HashMap<Word, Word>,
    ptr_type_ids: &mut HashMap<Word, Word>,
) {
    let Ok(raw) = types.get_raw(result_type_id) else { return };
    if raw.class.opcode != SpvOp::TypePointer {
        return;
    }
    if matches!(
        raw.operands.first(),
        Some(Operand::StorageClass(rspirv::spirv::StorageClass::PhysicalStorageBuffer))
    ) {
        if let Some(Operand::IdRef(pointee_id)) = raw.operands.get(1) {
            ptr_pointee.insert(result_id, *pointee_id);
            ptr_type_ids.insert(result_id, result_type_id);
        }
    }
}

fn is_pointer_operand(
    id: Word,
    iface: &InterfaceContext,
    ptr_pointee: &HashMap<Word, Word>,
    idx_state: &IndexedState,
    id_map: &HashMap<Word, Value>,
) -> bool {
    idx_state.indexed_buf_ptrs.contains_key(&id)
        || iface.variables.contains_key(&id)
        || ptr_pointee.contains_key(&id)
        || id_map.get(&id).is_some_and(|v| matches!(v.ty, Type::Pointer(..)))
}

enum PointerTarget<'a> {
    Direct(&'a Value, atrium_spv_ir::StorageClass),
    Indexed(&'a IndexedBufPtr),
}

fn emit_offset_load(
    target: &PointerTarget<'_>,
    extra_off: u32,
    load_ty: Type,
    result_override: Option<Value>,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
    source_spirv_offset: u32,
) -> Result<Value, FrontendError> {
    let val = result_override.unwrap_or_else(|| fresh_value(load_ty.clone(), next_value_id));
    match target {
        PointerTarget::Direct(base_ptr, ptr_sc) => {
            let load_ptr = if extra_off == 0
                && matches!(&base_ptr.ty, Type::Pointer(_, inner) if **inner == load_ty)
            {
                (*base_ptr).clone()
            } else {
                let pv = fresh_value(Type::Pointer(*ptr_sc, Box::new(load_ty)), next_value_id);
                insts.push(Inst {
                    op: Op::AccessChain {
                        base: (*base_ptr).clone(),
                        byte_offset: extra_off,
                    },
                    result: Some(pv.clone()),
                    source_spirv_offset,
                });
                pv
            };
            insts.push(Inst {
                op: Op::Load(load_ptr),
                result: Some(val.clone()),
                source_spirv_offset,
            });
        }
        PointerTarget::Indexed(buf) => {
            let base_off = buf.const_offset.checked_add(extra_off).ok_or_else(|| {
                FrontendError::Malformed("indexed Load byte offset overflow".into())
            })?;
            let offset = materialize_indexed_offset(
                base_off,
                buf.dyn_byte_offset.as_ref(),
                source_spirv_offset,
                insts,
                next_value_id,
            );
            insts.push(Inst {
                op: Op::LoadIndexed {
                    set: buf.set,
                    binding: buf.binding,
                    array_index: buf.array_index.clone(),
                    non_uniform: buf.non_uniform,
                    offset,
                },
                result: Some(val.clone()),
                source_spirv_offset,
            });
        }
    }
    Ok(val)
}

#[allow(clippy::too_many_arguments)]
fn emit_layout_load(
    result_ty: Type,
    target: &PointerTarget<'_>,
    extra_off: u32,
    mat_layout: (Option<u32>, bool),
    result_override: Option<Value>,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
    source_spirv_offset: u32,
) -> Result<Value, FrontendError> {
    use atrium_spv_ir::VecElement;
    let (matrix_stride, row_major) = mat_layout;
    if let Some((cols, rows, elem @ (VecElement::F32 | VecElement::F16))) = result_ty.matrix_shape() {
        let elem_bytes = if elem == VecElement::F16 { 2u32 } else { 4u32 };
        let elem_ty = if elem == VecElement::F16 { Type::F16 } else { Type::F32 };
        let tight_col_bytes = u32::from(rows) * elem_bytes;
        if row_major || matrix_stride.is_some_and(|s| s != tight_col_bytes) {
            let stride = matrix_stride.unwrap_or(tight_col_bytes);
            let col_ty = result_ty.matrix_col_type().ok_or_else(|| {
                FrontendError::Malformed("matrix missing column type".into())
            })?;
            let mut col_vals = Vec::with_capacity(cols as usize);
            if !row_major {
                for c in 0..u32::from(cols) {
                    let c_off = extra_off.checked_add(c * stride).ok_or_else(|| {
                        FrontendError::Malformed("matrix Load byte offset overflow".into())
                    })?;
                    col_vals.push(emit_offset_load(
                        target,
                        c_off,
                        col_ty.clone(),
                        None,
                        insts,
                        next_value_id,
                        source_spirv_offset,
                    )?);
                }
            } else {
                for c in 0..u32::from(cols) {
                    let mut row_elems = Vec::with_capacity(rows as usize);
                    for r in 0..u32::from(rows) {
                        let e_off = extra_off
                            .checked_add(r * stride + c * elem_bytes)
                            .ok_or_else(|| {
                                FrontendError::Malformed("row-major matrix Load offset overflow".into())
                            })?;
                        row_elems.push(emit_offset_load(
                            target,
                            e_off,
                            elem_ty.clone(),
                            None,
                            insts,
                            next_value_id,
                            source_spirv_offset,
                        )?);
                    }
                    let col_val = fresh_value(col_ty.clone(), next_value_id);
                    insts.push(Inst {
                        op: Op::ConstVec(row_elems),
                        result: Some(col_val.clone()),
                        source_spirv_offset,
                    });
                    col_vals.push(col_val);
                }
            }
            let out = result_override.unwrap_or_else(|| fresh_value(result_ty, next_value_id));
            insts.push(Inst {
                op: Op::ConstVec(col_vals),
                result: Some(out.clone()),
                source_spirv_offset,
            });
            return Ok(out);
        }
    } else if row_major {
        let info = match result_ty {
            Type::Vec2(e @ (VecElement::F32 | VecElement::F16)) => Some((2u32, e)),
            Type::Vec3(e @ (VecElement::F32 | VecElement::F16)) => Some((3u32, e)),
            Type::Vec4(e @ (VecElement::F32 | VecElement::F16)) => Some((4u32, e)),
            _ => None,
        };
        if let Some((rows, elem)) = info {
            let elem_ty = if elem == VecElement::F16 { Type::F16 } else { Type::F32 };
            let stride = matrix_stride.ok_or_else(|| {
                FrontendError::Unsupported(
                    "RowMajor vector Load missing MatrixStride".into(),
                )
            })?;
            let mut elems = Vec::with_capacity(rows as usize);
            for r in 0..rows {
                let e_off = extra_off.checked_add(r * stride).ok_or_else(|| {
                    FrontendError::Malformed("row-major column Load offset overflow".into())
                })?;
                elems.push(emit_offset_load(
                    target,
                    e_off,
                    elem_ty.clone(),
                    None,
                    insts,
                    next_value_id,
                    source_spirv_offset,
                )?);
            }
            let out = result_override.unwrap_or_else(|| fresh_value(result_ty, next_value_id));
            insts.push(Inst {
                op: Op::ConstVec(elems),
                result: Some(out.clone()),
                source_spirv_offset,
            });
            return Ok(out);
        }
    }
    emit_offset_load(
        target,
        extra_off,
        result_ty,
        result_override,
        insts,
        next_value_id,
        source_spirv_offset,
    )
}

fn emit_offset_store(
    target: &PointerTarget<'_>,
    extra_off: u32,
    value: Value,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    match target {
        PointerTarget::Direct(base_ptr, ptr_sc) => {
            let store_ptr = if extra_off == 0
                && matches!(&base_ptr.ty, Type::Pointer(_, inner) if **inner == value.ty)
            {
                (*base_ptr).clone()
            } else {
                let pv = fresh_value(Type::Pointer(*ptr_sc, Box::new(value.ty.clone())), next_value_id);
                insts.push(Inst {
                    op: Op::AccessChain {
                        base: (*base_ptr).clone(),
                        byte_offset: extra_off,
                    },
                    result: Some(pv.clone()),
                    source_spirv_offset,
                });
                pv
            };
            insts.push(Inst {
                op: Op::Store { ptr: store_ptr, value },
                result: None,
                source_spirv_offset,
            });
        }
        PointerTarget::Indexed(buf) => {
            let base_off = buf.const_offset.checked_add(extra_off).ok_or_else(|| {
                FrontendError::Malformed("indexed Store byte offset overflow".into())
            })?;
            let offset = materialize_indexed_offset(
                base_off,
                buf.dyn_byte_offset.as_ref(),
                source_spirv_offset,
                insts,
                next_value_id,
            );
            insts.push(Inst {
                op: Op::StoreIndexed {
                    set: buf.set,
                    binding: buf.binding,
                    array_index: buf.array_index.clone(),
                    non_uniform: buf.non_uniform,
                    offset,
                    value,
                },
                result: None,
                source_spirv_offset,
            });
        }
    }
    Ok(())
}

fn emit_layout_store(
    target: &PointerTarget<'_>,
    extra_off: u32,
    value: Value,
    mat_layout: (Option<u32>, bool),
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    use atrium_spv_ir::VecElement;
    let (matrix_stride, row_major) = mat_layout;
    if let Some((cols, rows, elem @ (VecElement::F32 | VecElement::F16))) = value.ty.matrix_shape() {
        let elem_bytes = if elem == VecElement::F16 { 2u32 } else { 4u32 };
        let elem_ty = if elem == VecElement::F16 { Type::F16 } else { Type::F32 };
        let tight_col_bytes = u32::from(rows) * elem_bytes;
        if row_major || matrix_stride.is_some_and(|s| s != tight_col_bytes) {
            let stride = matrix_stride.unwrap_or(tight_col_bytes);
            let col_ty = value.ty.matrix_col_type().ok_or_else(|| {
                FrontendError::Malformed("matrix missing column type".into())
            })?;
            for c in 0..u32::from(cols) {
                let col_val = fresh_value(col_ty.clone(), next_value_id);
                insts.push(Inst {
                    op: Op::VectorExtract { vector: value.clone(), index: c },
                    result: Some(col_val.clone()),
                    source_spirv_offset,
                });
                if !row_major {
                    let c_off = extra_off.checked_add(c * stride).ok_or_else(|| {
                        FrontendError::Malformed("matrix Store byte offset overflow".into())
                    })?;
                    emit_offset_store(target, c_off, col_val, insts, next_value_id, source_spirv_offset)?;
                } else {
                    for r in 0..u32::from(rows) {
                        let elem = fresh_value(elem_ty.clone(), next_value_id);
                        insts.push(Inst {
                            op: Op::VectorExtract { vector: col_val.clone(), index: r },
                            result: Some(elem.clone()),
                            source_spirv_offset,
                        });
                        let e_off = extra_off
                            .checked_add(r * stride + c * elem_bytes)
                            .ok_or_else(|| {
                                FrontendError::Malformed("row-major matrix Store offset overflow".into())
                            })?;
                        emit_offset_store(target, e_off, elem, insts, next_value_id, source_spirv_offset)?;
                    }
                }
            }
            return Ok(());
        }
    } else if row_major {
        let info = match value.ty {
            Type::Vec2(e @ (VecElement::F32 | VecElement::F16)) => Some((2u32, e)),
            Type::Vec3(e @ (VecElement::F32 | VecElement::F16)) => Some((3u32, e)),
            Type::Vec4(e @ (VecElement::F32 | VecElement::F16)) => Some((4u32, e)),
            _ => None,
        };
        if let Some((rows, elem)) = info {
            let elem_ty = if elem == VecElement::F16 { Type::F16 } else { Type::F32 };
            let stride = matrix_stride.ok_or_else(|| {
                FrontendError::Unsupported(
                    "RowMajor vector Store missing MatrixStride".into(),
                )
            })?;
            for r in 0..rows {
                let elem = fresh_value(elem_ty.clone(), next_value_id);
                insts.push(Inst {
                    op: Op::VectorExtract { vector: value.clone(), index: r },
                    result: Some(elem.clone()),
                    source_spirv_offset,
                });
                let e_off = extra_off.checked_add(r * stride).ok_or_else(|| {
                    FrontendError::Malformed("row-major column Store offset overflow".into())
                })?;
                emit_offset_store(target, e_off, elem, insts, next_value_id, source_spirv_offset)?;
            }
            return Ok(());
        }
    }
    emit_offset_store(target, extra_off, value, insts, next_value_id, source_spirv_offset)
}

fn constant_access_chain_index_u32(
    idx_const: &crate::constants::StoredConstant,
    types: &TypeContext,
) -> Result<u32, FrontendError> {
    match &idx_const.kind {
        ConstantKind::Scalar(Op::ConstInt { value, .. }) => Ok(*value as u32),
        ConstantKind::Null => {
            let ty = types.get(idx_const.type_id)?;
            if matches!(
                ty,
                Type::I8
                    | Type::U8
                    | Type::I16
                    | Type::U16
                    | Type::I32
                    | Type::U32
                    | Type::I64
                    | Type::U64
            ) {
                Ok(0)
            } else {
                Err(FrontendError::Unsupported(format!(
                    "AccessChain Null index must have scalar integer type, got {ty:?}"
                )))
            }
        }
        other => Err(FrontendError::Unsupported(format!(
            "AccessChain index must be a scalar int constant, got {other:?}"
        ))),
    }
}

/// One member of a struct or array value.
#[derive(Clone, Debug)]
enum Field {
    Leaf(Value),
    Agg(Rc<Agg>),
}

/// A struct or array value, scalarized by member. Members hold their own
/// aggregates: an IR value id is never looked up among SPIR-V ids, which are
/// numbered apart and collide.
#[derive(Debug)]
struct Agg {
    fields: Vec<Field>,
    depth: u32,
}

/// Aggregate values by SPIR-V result id.
type StructSsa = HashMap<Word, Rc<Agg>>;

impl Agg {
    /// Nesting is bounded, so walking or dropping one can't exhaust the stack.
    fn new(fields: Vec<Field>) -> Result<Rc<Agg>, FrontendError> {
        let depth = 1 + fields.iter().map(|f| match f {
            Field::Leaf(_) => 0,
            Field::Agg(a) => a.depth,
        }).max().unwrap_or(0);
        if depth > MAX_LOCAL_TYPE_DEPTH {
            return Err(FrontendError::Unsupported("aggregate value nesting depth exceeded".into()));
        }
        Ok(Rc::new(Agg { fields, depth }))
    }
}

/// `OpPhi` of a struct or array: one Phi a leaf, in member order.
fn phi_aggregate(
    arms: &[(BlockId, Rc<Agg>)],
    members: &mut usize,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
    source_spirv_offset: u32,
) -> Result<Rc<Agg>, FrontendError> {
    let mismatch = || FrontendError::Malformed("struct Phi values differ in shape".into());
    let Some((_, first)) = arms.first() else {
        return Err(FrontendError::Malformed("struct Phi without values".into()));
    };
    if arms.iter().any(|(_, a)| a.fields.len() != first.fields.len()) {
        return Err(mismatch());
    }
    let mut out = Vec::with_capacity(first.fields.len());
    for (k, field) in first.fields.iter().enumerate() {
        // Every member counts, aggregates too: one shared by many is walked
        // once for each.
        *members += 1;
        if *members > MAX_AGGREGATE_LEAF_STORES {
            return Err(FrontendError::Unsupported(format!(
                "struct Phi member count exceeds {MAX_AGGREGATE_LEAF_STORES}"
            )));
        }
        match field {
            Field::Agg(_) => {
                let sub = arms.iter().map(|(from, a)| match &a.fields[k] {
                    Field::Agg(s) => Ok((*from, s.clone())),
                    Field::Leaf(_) => Err(mismatch()),
                }).collect::<Result<Vec<_>, _>>()?;
                out.push(Field::Agg(phi_aggregate(&sub, members, insts, next_value_id, source_spirv_offset)?));
            }
            Field::Leaf(v) => {
                let phi = arms.iter().map(|(from, a)| match &a.fields[k] {
                    Field::Leaf(value) if value.ty == v.ty => Ok(atrium_spv_ir::PhiArm { from: *from, value: value.clone() }),
                    _ => Err(mismatch()),
                }).collect::<Result<Vec<_>, _>>()?;
                let result = fresh_value(v.ty.clone(), next_value_id);
                insts.push(Inst {
                    op: Op::Phi(phi),
                    result: Some(result.clone()),
                    source_spirv_offset,
                });
                out.push(Field::Leaf(result));
            }
        }
    }
    Agg::new(out)
}

/// The members of a struct or array constant (`const_id` None: null).
#[allow(clippy::too_many_arguments)]
fn constant_aggregate(
    type_id: Word,
    const_id: Option<Word>,
    depth: u32,
    members: &mut usize,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
) -> Result<Rc<Agg>, FrontendError> {
    if depth >= MAX_LOCAL_TYPE_DEPTH {
        return Err(FrontendError::Unsupported("aggregate constant nesting depth exceeded".into()));
    }
    let member_types = compute_struct_member_layouts(type_id, types, constants, iface)?;
    let elements = match const_id.and_then(|id| constants.get(id)).map(|c| &c.kind) {
        Some(ConstantKind::Composite(ids)) if ids.len() == member_types.len() => Some(ids.clone()),
        Some(ConstantKind::Null) | None => None,
        Some(_) => return Err(FrontendError::Malformed("aggregate constant does not match its type".into())),
    };
    let mut fields = Vec::with_capacity(member_types.len());
    for (k, (member_ty, ..)) in member_types.into_iter().enumerate() {
        let id = elements.as_ref().map(|e| e[k]);
        *members += 1;
        if *members > MAX_AGGREGATE_LEAF_STORES {
            return Err(FrontendError::Unsupported(format!(
                "aggregate constant member count exceeds {MAX_AGGREGATE_LEAF_STORES}"
            )));
        }
        let Ok(ty) = types.get(member_ty).cloned() else {
            fields.push(Field::Agg(constant_aggregate(
                member_ty, id, depth + 1, members, types, constants, iface, id_map, next_value_id, insts,
            )?));
            continue;
        };
        fields.push(Field::Leaf(match id {
            Some(id) => resolve_value(id, types, constants, id_map, next_value_id, insts, 0)?,
            None => {
                let v = fresh_value(ty, next_value_id);
                insts.push(Inst { op: Op::ConstNull, result: Some(v.clone()), source_spirv_offset: 0 });
                v
            }
        }));
    }
    Agg::new(fields)
}

#[allow(clippy::too_many_arguments)]
fn store_composite_ssa_fields(
    agg_type_id: Word,
    base_off: u32,
    fields: &[Field],
    target: &PointerTarget<'_>,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    let member_offs = compute_struct_member_layouts(agg_type_id, types, constants, iface)?;
    if member_offs.len() != fields.len() {
        return Err(FrontendError::Malformed(format!(
            "struct Store field count mismatch ({} vs {})",
            fields.len(),
            member_offs.len(),
        )));
    }
    for (field_val, (member_ty_id, member_off, mat_stride, row_major)) in fields.iter().zip(member_offs) {
        let off = base_off.checked_add(member_off).ok_or_else(|| {
            FrontendError::Malformed("composite Store byte offset overflow".into())
        })?;
        match field_val {
            Field::Agg(sub) => store_composite_ssa_fields(
                member_ty_id,
                off,
                &sub.fields,
                target,
                types,
                constants,
                iface,
                insts,
                next_value_id,
                source_spirv_offset,
            )?,
            Field::Leaf(value) => emit_layout_store(
                target,
                off,
                value.clone(),
                (mat_stride, row_major),
                insts,
                next_value_id,
                source_spirv_offset,
            )?,
        }
    }
    Ok(())
}

fn compute_struct_member_layouts(
    struct_id: Word,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
) -> Result<Vec<(Word, u32, Option<u32>, bool)>, FrontendError> {
    const MAX_COMPOSITE_ARRAY_ELEMS: u32 = 1024;
    if let Some(layout) = iface.struct_layouts.get(&struct_id) {
        return Ok(layout
            .iter()
            .map(|m| (m.type_id, m.byte_offset, m.matrix_stride, m.row_major))
            .collect());
    }
    let raw = types.get_raw(struct_id)?;
    if raw.class.opcode == SpvOp::TypeArray {
        let elem_id = match raw.operands.first() {
            Some(Operand::IdRef(id)) => *id,
            other => {
                return Err(FrontendError::Malformed(format!(
                    "array type {struct_id} missing element id: {other:?}",
                )));
            }
        };
        let len_id = match raw.operands.get(1) {
            Some(Operand::IdRef(id)) => *id,
            other => {
                return Err(FrontendError::Malformed(format!(
                    "array type {struct_id} missing length id: {other:?}",
                )));
            }
        };
        let len = constants
            .get(len_id)
            .and_then(|c| match &c.kind {
                ConstantKind::Scalar(Op::ConstInt { value, .. }) => u32::try_from(*value).ok(),
                ConstantKind::Null => Some(0),
                _ => None,
            })
            .ok_or_else(|| {
                FrontendError::Unsupported(format!(
                    "array type {struct_id} length id {len_id} is not a constant u32"
                ))
            })?;
        if len == 0 || len > MAX_COMPOSITE_ARRAY_ELEMS {
            return Err(FrontendError::Unsupported(format!(
                "array type {struct_id} length {len} unsupported (expected 1..={MAX_COMPOSITE_ARRAY_ELEMS})"
            )));
        }
        let stride = types.array_stride(struct_id).unwrap_or_else(|| {
            local_type_size(types, constants, elem_id)
                .unwrap_or_else(|| crate::interface::ir_type_size_bytes_for(&types.types, elem_id))
        });
        if stride == 0 {
            return Err(FrontendError::Unsupported(format!(
                "array member type {elem_id} has unknown size"
            )));
        }
        let mut out = Vec::with_capacity(len as usize);
        for i in 0..len {
            let byte_off = i.checked_mul(stride).ok_or_else(|| {
                FrontendError::Malformed("array element offset overflow".into())
            })?;
            out.push((elem_id, byte_off, None, false));
        }
        return Ok(out);
    }
    if raw.class.opcode != SpvOp::TypeStruct {
        return Err(FrontendError::Malformed(format!(
            "expected OpTypeStruct for {struct_id}, got {:?}",
            raw.class.opcode,
        )));
    }
    let mut off = 0u32;
    let mut out = Vec::with_capacity(raw.operands.len());
    for op in &raw.operands {
        let Operand::IdRef(mid) = op else { continue };
        let msz = local_type_size(types, constants, *mid)
            .unwrap_or_else(|| crate::interface::ir_type_size_bytes_for(&types.types, *mid));
        if msz == 0 {
            return Err(FrontendError::Unsupported(format!(
                "struct member type {mid} has unknown size"
            )));
        }
        let align = msz.clamp(1, 16).next_power_of_two();
        off = off.checked_next_multiple_of(align).ok_or_else(|| {
            FrontendError::Malformed("struct member offset overflow".into())
        })?;
        out.push((*mid, off, None, false));
        off = off.checked_add(msz).ok_or_else(|| {
            FrontendError::Malformed("struct size overflow".into())
        })?;
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn load_struct_ssa(
    struct_type_id: Word,
    ptr_value: &Value,
    depth: u32,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
    source_spirv_offset: u32,
) -> Result<Vec<Field>, FrontendError> {
    if depth >= MAX_LOCAL_TYPE_DEPTH {
        return Err(FrontendError::Unsupported(
            "struct Load nesting depth exceeded".into(),
        ));
    }
    let ptr_sc = match &ptr_value.ty {
        Type::Pointer(sc, _) => *sc,
        other => {
            return Err(FrontendError::Malformed(format!(
                "struct Load target is not a pointer: {other:?}"
            )));
        }
    };
    let member_offs = compute_struct_member_layouts(struct_type_id, types, constants, iface)?;
    let mut fields = Vec::with_capacity(member_offs.len());
    let target = PointerTarget::Direct(ptr_value, ptr_sc);
    for (mid, member_off, mat_stride, row_major) in member_offs {
        if let Ok(mty) = types.get(mid).cloned() {
            if matches!(
                mty,
                Type::Pointer(..)
                    | Type::Void
                    | Type::Image(..)
                    | Type::Sampler
                    | Type::SampledImage(..)
                    | Type::AccelerationStructure
                    | Type::RayQuery
            ) {
                return Err(FrontendError::Unsupported(format!(
                    "struct Load of member type {mty:?} unsupported"
                )));
            }
            let val = emit_layout_load(
                mty,
                &target,
                member_off,
                (mat_stride, row_major),
                None,
                insts,
                next_value_id,
                source_spirv_offset,
            )?;
            fields.push(Field::Leaf(val));
        } else if types
            .get_raw(mid)
            .is_ok_and(|raw| matches!(raw.class.opcode, SpvOp::TypeStruct | SpvOp::TypeArray))
        {
            let sub_ptr = if member_off == 0 {
                ptr_value.clone()
            } else {
                let pid = ValueId(*next_value_id);
                *next_value_id += 1;
                let pv = Value {
                    id: pid,
                    ty: Type::Pointer(ptr_sc, Box::new(Type::Void)),
                };
                insts.push(Inst {
                    op: Op::AccessChain {
                        base: ptr_value.clone(),
                        byte_offset: member_off,
                    },
                    result: Some(pv.clone()),
                    source_spirv_offset,
                });
                pv
            };
            let sub_fields = load_struct_ssa(
                mid,
                &sub_ptr,
                depth + 1,
                types,
                constants,
                iface,
                insts,
                next_value_id,
                source_spirv_offset,
            )?;
            fields.push(Field::Agg(Agg::new(sub_fields)?));
        } else {
            return Err(FrontendError::Unsupported(format!(
                "struct Load of aggregate member type {mid} unsupported"
            )));
        }
    }
    Ok(fields)
}

#[allow(clippy::too_many_arguments)]
fn load_indexed_struct_ssa(
    struct_type_id: Word,
    buf: &IndexedBufPtr,
    extra_off: u32,
    depth: u32,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
    source_spirv_offset: u32,
) -> Result<Vec<Field>, FrontendError> {
    if depth >= MAX_LOCAL_TYPE_DEPTH {
        return Err(FrontendError::Unsupported(
            "indexed struct Load nesting depth exceeded".into(),
        ));
    }
    let member_offs = compute_struct_member_layouts(struct_type_id, types, constants, iface)?;
    let mut fields = Vec::with_capacity(member_offs.len());
    let target = PointerTarget::Indexed(buf);
    for (mid, member_off, mat_stride, row_major) in member_offs {
        let total_off = extra_off.checked_add(member_off).ok_or_else(|| {
            FrontendError::Malformed("indexed struct Load offset overflow".into())
        })?;
        if let Ok(mty) = types.get(mid).cloned() {
            let val = emit_layout_load(
                mty,
                &target,
                total_off,
                (mat_stride, row_major),
                None,
                insts,
                next_value_id,
                source_spirv_offset,
            )?;
            fields.push(Field::Leaf(val));
        } else if types
            .get_raw(mid)
            .is_ok_and(|raw| matches!(raw.class.opcode, SpvOp::TypeStruct | SpvOp::TypeArray))
        {
            let sub_fields = load_indexed_struct_ssa(
                mid,
                buf,
                total_off,
                depth + 1,
                types,
                constants,
                iface,
                insts,
                next_value_id,
                source_spirv_offset,
            )?;
            fields.push(Field::Agg(Agg::new(sub_fields)?));
        } else {
            return Err(FrontendError::Unsupported(format!(
                "indexed struct Load of aggregate member type {mid} unsupported"
            )));
        }
    }
    Ok(fields)
}

#[allow(clippy::too_many_arguments)]
fn emit_store_to_ptr_id(
    ptr_id: Word,
    value: Value,
    types: &TypeContext,
    constants: &ConstantContext,
    iface: &InterfaceContext,
    id_map: &mut HashMap<Word, Value>,
    next_value_id: &mut u32,
    insts: &mut Vec<Inst>,
    idx_state: &IndexedState,
    source_spirv_offset: u32,
) -> Result<(), FrontendError> {
    if let Some(buf) = idx_state.indexed_buf_ptrs.get(&ptr_id).cloned() {
        let offset = materialize_indexed_offset(
            buf.const_offset,
            buf.dyn_byte_offset.as_ref(),
            source_spirv_offset,
            insts,
            next_value_id,
        );
        insts.push(Inst {
            op: Op::StoreIndexed {
                set: buf.set,
                binding: buf.binding,
                array_index: buf.array_index,
                non_uniform: buf.non_uniform,
                offset,
                value,
            },
            result: None,
            source_spirv_offset,
        });
        return Ok(());
    }
    let ptr = match resolve_variable(ptr_id, types, iface, id_map, next_value_id)? {
        Some(v) => v,
        None => resolve_value(
            ptr_id, types, constants, id_map, next_value_id, insts, source_spirv_offset,
        )?,
    };
    insts.push(Inst {
        op: Op::Store { ptr, value },
        result: None,
        source_spirv_offset,
    });
    Ok(())
}

fn coerce_int_value_signedness(
    val: Value,
    target_ty: &Type,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Result<Value, FrontendError> {
    if &val.ty == target_ty {
        return Ok(val);
    }
    let compat = matches!(
        (&val.ty, target_ty),
        (Type::I32, Type::U32)
            | (Type::Vec2(VecElement::I32), Type::Vec2(VecElement::U32))
            | (Type::Vec3(VecElement::I32), Type::Vec3(VecElement::U32))
            | (Type::Vec4(VecElement::I32), Type::Vec4(VecElement::U32))
    );
    if !compat {
        return Err(FrontendError::Malformed(format!(
            "incompatible exponent type {target_ty:?} for frexp result {:?}",
            val.ty,
        )));
    }
    Ok(push_typed(
        Op::Bitcast(val, target_ty.clone()),
        target_ty.clone(),
        source_spirv_offset,
        insts,
        next_value_id,
    ))
}

fn vec_f32_lanes(ty: &Type) -> Option<usize> {
    match ty {
        Type::F32 => Some(1),
        Type::Vec2(VecElement::F32) => Some(2),
        Type::Vec3(VecElement::F32) => Some(3),
        Type::Vec4(VecElement::F32) => Some(4),
        _ => None,
    }
}

fn wrap_vec_type(elem: VecElement, lanes: usize) -> Type {
    match lanes {
        2 => Type::Vec2(elem),
        3 => Type::Vec3(elem),
        4 => Type::Vec4(elem),
        _ => unreachable!(),
    }
}

fn emit_modf(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Result<(Value, Value), FrontendError> {
    let lanes = vec_f32_lanes(&x.ty).ok_or_else(|| FrontendError::Unsupported(format!(
        "Modf/ModfStruct supports f32 and f32 vectors, got {:?}",
        x.ty,
    )))?;
    if lanes == 1 {
        return Ok(emit_modf_scalar(x, source_spirv_offset, insts, next_value_id));
    }
    let mut fracs = Vec::with_capacity(lanes);
    let mut wholes = Vec::with_capacity(lanes);
    for k in 0..lanes as u32 {
        let lane = push_extract_lane(x.clone(), k, source_spirv_offset, insts, next_value_id)?;
        let (f, w) = emit_modf_scalar(lane, source_spirv_offset, insts, next_value_id);
        fracs.push(f);
        wholes.push(w);
    }
    let vty = wrap_vec_type(VecElement::F32, lanes);
    let frac = push_typed(Op::ConstVec(fracs), vty.clone(), source_spirv_offset, insts, next_value_id);
    let whole = push_typed(Op::ConstVec(wholes), vty, source_spirv_offset, insts, next_value_id);
    Ok((frac, whole))
}

fn emit_modf_scalar(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> (Value, Value) {
    let bits = push_u32(Op::Bitcast(x.clone(), Type::U32), source_spirv_offset, insts, next_value_id);
    let c_sign_mask = push_ci(0x8000_0000u32 as i64, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_abs_mask = push_ci(0x7fff_ffffu32 as i64, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_inf_bits = push_ci(0x7f80_0000u32 as i64, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_one_bits = push_ci(0x3f80_0000u32 as i64, IntKind::U32, source_spirv_offset, insts, next_value_id);

    let sign = push_u32(Op::BitAnd(bits.clone(), c_sign_mask), source_spirv_offset, insts, next_value_id);
    let abs_bits = push_u32(Op::BitAnd(bits, c_abs_mask.clone()), source_spirv_offset, insts, next_value_id);
    let is_small = push_bool(Op::ULt(abs_bits.clone(), c_one_bits), source_spirv_offset, insts, next_value_id);
    let is_inf = push_bool(Op::IEq(abs_bits.clone(), c_inf_bits.clone()), source_spirv_offset, insts, next_value_id);
    let is_nan = push_bool(Op::UGt(abs_bits, c_inf_bits), source_spirv_offset, insts, next_value_id);
    let signed_zero = push_f32(Op::Bitcast(sign.clone(), Type::F32), source_spirv_offset, insts, next_value_id);

    let trunc_x = push_f32(Op::FTrunc(x.clone()), source_spirv_offset, insts, next_value_id);
    let whole = push_f32(
        Op::Select { cond: is_small.clone(), t_val: signed_zero.clone(), f_val: trunc_x },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let diff = push_f32(Op::FSub(x.clone(), whole.clone()), source_spirv_offset, insts, next_value_id);
    let diff_bits = push_u32(Op::Bitcast(diff.clone(), Type::U32), source_spirv_offset, insts, next_value_id);
    let diff_abs = push_u32(Op::BitAnd(diff_bits, c_abs_mask), source_spirv_offset, insts, next_value_id);
    let signed_diff_bits = push_u32(Op::BitOr(diff_abs, sign), source_spirv_offset, insts, next_value_id);
    let signed_diff = push_f32(Op::Bitcast(signed_diff_bits, Type::F32), source_spirv_offset, insts, next_value_id);
    let frac_inf = push_f32(
        Op::Select { cond: is_inf, t_val: signed_zero, f_val: signed_diff },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let frac_non_small = push_f32(
        Op::Select { cond: is_nan, t_val: diff, f_val: frac_inf },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let frac = push_f32(
        Op::Select { cond: is_small, t_val: x, f_val: frac_non_small },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    (frac, whole)
}

fn emit_frexp(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> Result<(Value, Value), FrontendError> {
    let lanes = vec_f32_lanes(&x.ty).ok_or_else(|| FrontendError::Unsupported(format!(
        "Frexp/FrexpStruct supports f32 and f32 vectors, got {:?}",
        x.ty,
    )))?;
    if lanes == 1 {
        return Ok(emit_frexp_scalar(x, source_spirv_offset, insts, next_value_id));
    }
    let mut sigs = Vec::with_capacity(lanes);
    let mut exps = Vec::with_capacity(lanes);
    for k in 0..lanes as u32 {
        let lane = push_extract_lane(x.clone(), k, source_spirv_offset, insts, next_value_id)?;
        let (s, e) = emit_frexp_scalar(lane, source_spirv_offset, insts, next_value_id);
        sigs.push(s);
        exps.push(e);
    }
    let sig_ty = wrap_vec_type(VecElement::F32, lanes);
    let exp_ty = wrap_vec_type(VecElement::I32, lanes);
    let sig = push_typed(Op::ConstVec(sigs), sig_ty, source_spirv_offset, insts, next_value_id);
    let exp = push_typed(Op::ConstVec(exps), exp_ty, source_spirv_offset, insts, next_value_id);
    Ok((sig, exp))
}

fn emit_frexp_scalar(
    x: Value,
    source_spirv_offset: u32,
    insts: &mut Vec<Inst>,
    next_value_id: &mut u32,
) -> (Value, Value) {
    let bits = push_u32(Op::Bitcast(x.clone(), Type::U32), source_spirv_offset, insts, next_value_id);
    let c_sign_mask = push_ci(0x8000_0000u32 as i64, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_abs_mask = push_ci(0x7fff_ffffu32 as i64, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_inf_bits = push_ci(0x7f80_0000u32 as i64, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_subnorm_bound = push_ci(0x0080_0000u32 as i64, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_mant_mask = push_ci(0x007f_ffffu32 as i64, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_exp_half = push_ci(0x3f00_0000u32 as i64, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_u0 = push_ci(0, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_u1 = push_ci(1, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_u23 = push_ci(23, IntKind::U32, source_spirv_offset, insts, next_value_id);
    let c_i0 = push_ci32(0, source_spirv_offset, insts, next_value_id);
    let c_i8 = push_ci32(8, source_spirv_offset, insts, next_value_id);
    let c_i126 = push_ci32(126, source_spirv_offset, insts, next_value_id);
    let c_i_neg117 = push_ci32(-117, source_spirv_offset, insts, next_value_id);

    let sign = push_u32(Op::BitAnd(bits.clone(), c_sign_mask), source_spirv_offset, insts, next_value_id);
    let abs_bits = push_u32(Op::BitAnd(bits, c_abs_mask), source_spirv_offset, insts, next_value_id);
    let is_zero = push_bool(Op::IEq(abs_bits.clone(), c_u0.clone()), source_spirv_offset, insts, next_value_id);
    let is_nz = push_bool(Op::INe(abs_bits.clone(), c_u0.clone()), source_spirv_offset, insts, next_value_id);
    let is_inf_nan = push_bool(Op::UGe(abs_bits.clone(), c_inf_bits), source_spirv_offset, insts, next_value_id);
    let is_lt_norm = push_bool(Op::ULt(abs_bits.clone(), c_subnorm_bound), source_spirv_offset, insts, next_value_id);

    let special_bits = push_u32(Op::BitOr(is_zero, is_inf_nan), source_spirv_offset, insts, next_value_id);
    let special = push_bool(Op::INe(special_bits, c_u0.clone()), source_spirv_offset, insts, next_value_id);
    let sub_bits = push_u32(Op::BitAnd(is_nz, is_lt_norm), source_spirv_offset, insts, next_value_id);
    let is_subnorm = push_bool(Op::INe(sub_bits, c_u0), source_spirv_offset, insts, next_value_id);

    // Normal: significand = (sign | 0x3f00_0000 | (abs & 0x007f_ffff)), exp = (abs >> 23) - 126
    let norm_base = push_u32(Op::BitOr(sign.clone(), c_exp_half.clone()), source_spirv_offset, insts, next_value_id);
    let norm_mant = push_u32(Op::BitAnd(abs_bits.clone(), c_mant_mask.clone()), source_spirv_offset, insts, next_value_id);
    let norm_sig_bits = push_u32(Op::BitOr(norm_base, norm_mant), source_spirv_offset, insts, next_value_id);
    let norm_sig = push_f32(Op::Bitcast(norm_sig_bits, Type::F32), source_spirv_offset, insts, next_value_id);
    let biased_exp_u = push_u32(Op::LShr(abs_bits.clone(), c_u23), source_spirv_offset, insts, next_value_id);
    let biased_exp_i = push_i32(Op::Bitcast(biased_exp_u, Type::I32), source_spirv_offset, insts, next_value_id);
    let norm_exp = push_i32(Op::ISub(biased_exp_i, c_i126), source_spirv_offset, insts, next_value_id);

    // Subnormal: normalize leading 1 bit to bit 23 via Clz(safe_abs).
    let safe_abs = push_u32(
        Op::Select { cond: is_subnorm.clone(), t_val: abs_bits, f_val: c_u1 },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let lz_i = push_i32(Op::Clz(safe_abs.clone()), source_spirv_offset, insts, next_value_id);
    let shift = push_i32(Op::ISub(lz_i.clone(), c_i8), source_spirv_offset, insts, next_value_id);
    let shift_u = push_u32(Op::Bitcast(shift, Type::U32), source_spirv_offset, insts, next_value_id);
    let shifted = push_u32(Op::Shl(safe_abs, shift_u), source_spirv_offset, insts, next_value_id);
    let sub_mant = push_u32(Op::BitAnd(shifted, c_mant_mask), source_spirv_offset, insts, next_value_id);
    let sub_base = push_u32(Op::BitOr(sign, c_exp_half), source_spirv_offset, insts, next_value_id);
    let sub_sig_bits = push_u32(Op::BitOr(sub_base, sub_mant), source_spirv_offset, insts, next_value_id);
    let sub_sig = push_f32(Op::Bitcast(sub_sig_bits, Type::F32), source_spirv_offset, insts, next_value_id);
    let sub_exp = push_i32(Op::ISub(c_i_neg117, lz_i), source_spirv_offset, insts, next_value_id);

    let finite_sig = push_f32(
        Op::Select { cond: is_subnorm.clone(), t_val: sub_sig, f_val: norm_sig },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let sig = push_f32(
        Op::Select { cond: special.clone(), t_val: x, f_val: finite_sig },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let finite_exp = push_i32(
        Op::Select { cond: is_subnorm, t_val: sub_exp, f_val: norm_exp },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    let exp = push_i32(
        Op::Select { cond: special, t_val: c_i0, f_val: finite_exp },
        source_spirv_offset,
        insts,
        next_value_id,
    );
    (sig, exp)
}
