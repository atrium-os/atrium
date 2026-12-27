//! Storage buffers in their first form.
//!
//! SPIR-V up to 1.3 (what glslang writes for `vulkan1.0`) declares one as a
//! `Uniform` variable of a `BufferBlock` struct. Everything after this pass
//! knows it only as a `StorageBuffer` variable of a `Block` struct: a uniform
//! block is read-only, has a small fixed range and is not bounds checked, none
//! of which holds for a storage buffer.
//!
//! A pointer into such a buffer has a `Uniform` pointer type, which may be the
//! very type id that pointers into real uniform blocks have, so the pointers
//! are retyped one by one, following each variable's access chains.

use crate::error::FrontendError;
use rspirv::dr::{Instruction, Module, Operand};
use rspirv::spirv::{Decoration, Op, StorageClass, Word};
use std::collections::{HashMap, HashSet};

fn is_uniform_pointer(inst: &Instruction) -> bool {
    inst.class.opcode == Op::TypePointer
        && matches!(inst.operands.first(), Some(Operand::StorageClass(StorageClass::Uniform)))
}

/// The pointer an instruction's result is made from, if it is made from one.
fn pointer_base(inst: &Instruction) -> Option<Word> {
    match (inst.class.opcode, inst.operands.first()) {
        (
            Op::AccessChain | Op::InBoundsAccessChain | Op::PtrAccessChain
            | Op::InBoundsPtrAccessChain | Op::CopyObject,
            Some(Operand::IdRef(base)),
        ) => Some(*base),
        _ => None,
    }
}

/// Rewrite every `BufferBlock` storage buffer in `m`, whose calls are already
/// inlined. Returns false if there were none; afterwards there are none.
pub fn rewrite_buffer_blocks(m: &mut Module) -> Result<bool, FrontendError> {
    let mut blocks: HashSet<Word> = HashSet::new();
    for inst in &mut m.annotations {
        if inst.class.opcode != Op::Decorate {
            continue;
        }
        if let [Operand::IdRef(target), Operand::Decoration(kind), ..] = inst.operands.as_mut_slice() {
            if *kind == Decoration::BufferBlock {
                *kind = Decoration::Block;
                blocks.insert(*target);
            }
        }
    }
    if blocks.is_empty() {
        return Ok(false);
    }

    // Uniform pointer types, and those to a storage block or an array of them.
    let mut pointee: HashMap<Word, Word> = HashMap::new();
    let mut elem: HashMap<Word, Word> = HashMap::new();
    for inst in &m.types_global_values {
        let Some(id) = inst.result_id else { continue };
        match (inst.class.opcode, inst.operands.as_slice()) {
            (Op::TypeArray | Op::TypeRuntimeArray, [Operand::IdRef(e), ..]) => {
                elem.insert(id, *e);
            }
            (Op::TypePointer, [_, Operand::IdRef(p)]) if is_uniform_pointer(inst) => {
                pointee.insert(id, *p);
            }
            _ => {}
        }
    }
    let holds_block = |ptr_type: Word| {
        pointee.get(&ptr_type).is_some_and(|p| {
            blocks.contains(p) || elem.get(p).is_some_and(|e| blocks.contains(e))
        })
    };

    // Everything that points into a storage block.
    let mut work: Vec<Word> = m.types_global_values.iter()
        .filter(|i| i.class.opcode == Op::Variable && i.result_type.is_some_and(holds_block))
        .filter_map(|i| i.result_id)
        .collect();
    let mut made_from: HashMap<Word, Vec<Word>> = HashMap::new();
    for inst in m.functions.iter().flat_map(|f| &f.blocks).flat_map(|b| &b.instructions) {
        if let (Some(id), Some(base)) = (inst.result_id, pointer_base(inst)) {
            made_from.entry(base).or_default().push(id);
        }
    }
    let mut storage: HashSet<Word> = HashSet::new();
    while let Some(id) = work.pop() {
        if storage.insert(id) {
            work.extend(made_from.get(&id).into_iter().flatten());
        }
    }

    // Each uniform pointer type gets a storage buffer twin.
    let mut bound = m.header.as_ref().map_or(0, |h| h.bound);
    let mut twins: HashMap<Word, Word> = HashMap::new();
    let mut types = Vec::with_capacity(m.types_global_values.len() + pointee.len());
    for inst in std::mem::take(&mut m.types_global_values) {
        let twin = match inst.result_id {
            Some(id) if is_uniform_pointer(&inst) => Some((id, inst.clone())),
            _ => None,
        };
        types.push(inst);
        if let Some((id, mut twin)) = twin {
            let new = bound;
            bound = bound.checked_add(1).ok_or_else(|| {
                FrontendError::Unsupported("too many ids for storage buffer pointers".into())
            })?;
            twin.result_id = Some(new);
            twin.operands[0] = Operand::StorageClass(StorageClass::StorageBuffer);
            twins.insert(id, new);
            types.push(twin);
        }
    }
    m.types_global_values = types;
    if let Some(h) = m.header.as_mut() {
        h.bound = bound;
    }

    let insts = m.types_global_values.iter_mut().chain(
        m.functions.iter_mut().flat_map(|f| &mut f.blocks).flat_map(|b| &mut b.instructions),
    );
    for inst in insts {
        let op = inst.class.opcode;
        if inst.result_id.is_some_and(|id| storage.contains(&id)) {
            // A chain whose type was not a uniform pointer is not valid.
            let twin = inst.result_type.and_then(|t| twins.get(&t)).ok_or_else(|| {
                FrontendError::Malformed("pointer into a BufferBlock is not a Uniform pointer".into())
            })?;
            inst.result_type = Some(*twin);
            if op == Op::Variable {
                inst.operands[0] = Operand::StorageClass(StorageClass::StorageBuffer);
            }
        } else if matches!(op, Op::Phi | Op::Select)
            && inst.operands.iter().any(|o| matches!(o, Operand::IdRef(id) if storage.contains(id)))
        {
            return Err(FrontendError::Unsupported(
                "a pointer into a BufferBlock chosen by Phi or Select".into(),
            ));
        }
    }
    Ok(true)
}
