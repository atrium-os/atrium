//! Prove the byte footprint of the kernel before admitting it to the GPU VM.
use super::{frame::Access, RetainedStage};
use aqueduct_gpu::Tier2ComputeStateBlob;
use atrium_gir::{Node, Op, Space, Stage, Ty};
use atrium_gpu_app::CodeHeader;
use rspirv::dr::Operand::*;
use rspirv::spirv::{self, Op as Spv, StorageClass};
use std::collections::{HashMap, HashSet};

pub(super) struct Kernel {
    pub code: Vec<u8>,
    pub access: Access,
    pub num_workgroups: bool,
}

// Keep the frontend input finite and acyclic. The post-optimization GIR
// check separately proves what the resulting machine code can address.
fn check_input(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > 4096 {
        return Err("native shader exceeds 4096 bytes".into());
    }
    let module = rspirv::dr::load_bytes(bytes).map_err(|e| e.to_string())?;
    let bound = module.header.as_ref().ok_or("missing SPIR-V header")?.bound;
    if !(1..=256).contains(&bound)
        || module.functions.len() != 1
        || module.entry_points.len() != 1
        || module.execution_modes.len() != 1
        || module.capabilities.len() != 1
        || module.functions[0].blocks.len() != 1
    {
        return Err("expected one bounded straight-line compute entry".into());
    }
    let mut ids = HashSet::new();
    let function = module.functions[0]
        .def
        .as_ref()
        .and_then(|f| f.result_id)
        .ok_or("missing entry function")?;
    let mut types = HashMap::new();
    let mut pointed_types = HashMap::new();
    let mut constants = HashMap::new();
    let mut addresses = HashSet::new();
    let mut nwg_loads = HashSet::new();
    let mut nwg_scalars = HashSet::new();
    let mut ssbo = None;
    let mut nwg_var = None;
    let mut interface: Vec<u32> = Vec::new();
    for inst in module.all_inst_iter() {
        if let Some(id) = inst.result_id {
            if id == 0 || id >= bound || !ids.insert(id) {
                return Err("invalid SPIR-V result id".into());
            }
        }
        if inst.result_type.is_some_and(|id| !types.contains_key(&id))
            || inst
                .operands
                .iter()
                .any(|o| matches!(o, IdRef(id) if *id == 0 || *id >= bound))
        {
            return Err("invalid SPIR-V reference".into());
        }
        let operands = inst.operands.as_slice();
        let kind = inst.class.opcode;
        let valid = match kind {
            Spv::TypeInt => matches!(operands, [LiteralBit32(32), LiteralBit32(0 | 1)]),
            Spv::TypeVector => {
                matches!(operands, [IdRef(t), LiteralBit32(3)] if types.get(t) == Some(&Spv::TypeInt))
            }
            Spv::TypeVoid => operands.is_empty(),
            Spv::TypeFunction => {
                matches!(operands, [IdRef(t)] if types.get(t) == Some(&Spv::TypeVoid))
            }
            Spv::TypeRuntimeArray => {
                matches!(operands, [IdRef(t)] if types.get(t) == Some(&Spv::TypeInt))
            }
            Spv::TypeStruct => {
                matches!(operands, [IdRef(t)] if types.get(t) == Some(&Spv::TypeRuntimeArray))
            }
            Spv::TypePointer => match operands {
                [rspirv::dr::Operand::StorageClass(StorageClass::StorageBuffer), IdRef(t)] => {
                    matches!(types.get(t), Some(Spv::TypeInt | Spv::TypeStruct))
                }
                [rspirv::dr::Operand::StorageClass(StorageClass::Input), IdRef(t)] => {
                    types.get(t) == Some(&Spv::TypeVector)
                }
                _ => false,
            },
            Spv::Decorate => matches!(
                operands,
                [IdRef(_), Decoration(rspirv::spirv::Decoration::Block)]
                    | [
                        IdRef(_),
                        Decoration(rspirv::spirv::Decoration::ArrayStride),
                        LiteralBit32(4)
                    ]
                    | [
                        IdRef(_),
                        Decoration(
                            rspirv::spirv::Decoration::DescriptorSet
                                | rspirv::spirv::Decoration::Binding
                        ),
                        LiteralBit32(0)
                    ]
                    | [
                        IdRef(_),
                        Decoration(rspirv::spirv::Decoration::BuiltIn),
                        BuiltIn(spirv::BuiltIn::NumWorkgroups)
                    ]
            ),
            Spv::MemberDecorate => matches!(
                operands,
                [
                    IdRef(_),
                    LiteralBit32(0),
                    Decoration(rspirv::spirv::Decoration::Offset),
                    LiteralBit32(0)
                ]
            ),
            Spv::AccessChain => {
                if let [IdRef(base), IdRef(member), IdRef(index)] = operands {
                    let scalar_pointer =
                        inst.result_type.and_then(|t| pointed_types.get(&t)) == Some(&Spv::TypeInt);
                    // A negative or overflowing word index cannot alias the start of a buffer.
                    let valid = scalar_pointer
                        && Some(*base) == ssbo
                        && constants.get(member) == Some(&0)
                        && constants.get(index).is_some_and(|&i| i < (1 << 24));
                    if valid {
                        addresses.insert(inst.result_id.ok_or("missing access result")?);
                    }
                    valid
                } else {
                    false
                }
            }
            Spv::Load => {
                if let [IdRef(ptr)] = operands {
                    let valid = Some(*ptr) == nwg_var
                        && inst.result_type.and_then(|t| types.get(&t)) == Some(&Spv::TypeVector);
                    if valid {
                        nwg_loads.insert(inst.result_id.ok_or("missing load result")?);
                    }
                    valid
                } else {
                    false
                }
            }
            Spv::CompositeExtract => {
                if let [IdRef(vec_id), LiteralBit32(0 | 1 | 2)] = operands {
                    let valid = nwg_loads.contains(vec_id)
                        && inst.result_type.and_then(|t| types.get(&t)) == Some(&Spv::TypeInt);
                    if valid {
                        nwg_scalars.insert(inst.result_id.ok_or("missing extract result")?);
                    }
                    valid
                } else {
                    false
                }
            }
            Spv::Store => {
                matches!(
                    operands,
                    [IdRef(ptr), IdRef(value)]
                        if addresses.contains(ptr)
                            && (constants.contains_key(value) || nwg_scalars.contains(value))
                )
            }
            Spv::Constant => {
                if let [LiteralBit32(bits)] = operands {
                    constants.insert(inst.result_id.ok_or("missing scalar id")?, *bits);
                    inst.result_type.and_then(|id| types.get(&id)) == Some(&Spv::TypeInt)
                } else {
                    false
                }
            }
            Spv::Capability => matches!(operands, [Capability(spirv::Capability::Shader)]),
            Spv::MemoryModel => matches!(
                operands,
                [
                    AddressingModel(spirv::AddressingModel::Logical),
                    MemoryModel(spirv::MemoryModel::GLSL450)
                ]
            ),
            Spv::EntryPoint => {
                if let [ExecutionModel(spirv::ExecutionModel::GLCompute), IdRef(entry), LiteralString(name), rest @ ..] =
                    operands
                {
                    if *entry == function && name == "main" && !rest.is_empty() && rest.len() <= 2 {
                        let mut ok = true;
                        for op in rest {
                            if let IdRef(id) = op {
                                interface.push(*id);
                            } else {
                                ok = false;
                            }
                        }
                        ok
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            Spv::ExecutionMode => {
                matches!(operands,[IdRef(entry), ExecutionMode(spirv::ExecutionMode::LocalSize), LiteralBit32(1), LiteralBit32(1), LiteralBit32(1)] if *entry == function)
            }
            Spv::Variable => match operands {
                [rspirv::dr::Operand::StorageClass(StorageClass::StorageBuffer)] => {
                    let valid = ssbo.is_none()
                        && inst.result_type.and_then(|t| pointed_types.get(&t))
                            == Some(&Spv::TypeStruct);
                    ssbo = inst.result_id;
                    valid && ssbo.is_some_and(|id| interface.contains(&id))
                }
                [rspirv::dr::Operand::StorageClass(StorageClass::Input)] => {
                    let valid = nwg_var.is_none()
                        && inst.result_type.and_then(|t| pointed_types.get(&t))
                            == Some(&Spv::TypeVector);
                    nwg_var = inst.result_id;
                    valid && nwg_var.is_some_and(|id| interface.contains(&id))
                }
                _ => false,
            },
            Spv::Function => {
                matches!(operands,[FunctionControl(control), IdRef(signature)] if control.is_empty() && types.get(signature)==Some(&Spv::TypeFunction))
                    && inst.result_type.and_then(|t| types.get(&t)) == Some(&Spv::TypeVoid)
            }
            Spv::Label | Spv::Return | Spv::FunctionEnd => operands.is_empty(),
            _ => false,
        };
        if !valid {
            return Err(format!(
                "outside native scalar-store shader profile: {kind:?}"
            ));
        }
        if matches!(
            kind,
            Spv::TypeVoid
                | Spv::TypeInt
                | Spv::TypeVector
                | Spv::TypeFunction
                | Spv::TypeRuntimeArray
                | Spv::TypeStruct
                | Spv::TypePointer
        ) {
            let id = inst.result_id.ok_or("missing type id")?;
            if let (Spv::TypePointer, [_, IdRef(pointee)]) = (kind, operands) {
                pointed_types.insert(id, *types.get(pointee).ok_or("missing pointee")?);
            }
            types.insert(id, kind);
        }
    }
    Ok(())
}

pub(super) fn compile(bytes: &[u8], state: &Tier2ComputeStateBlob) -> Result<Kernel, String> {
    let retained = RetainedStage::identify(bytes);
    let local_size = if retained.is_some() {
        [8, 8, 1]
    } else {
        [1; 3]
    };
    if [state.local_size_x, state.local_size_y, state.local_size_z] != local_size
        || state.ssbo_binding_count != 1
        || state.workgroup_size != 0
        || state.uses_barrier
        || !state.spec_overrides.is_empty()
    {
        return Err("unsupported native compute pipeline state".into());
    }
    if retained.is_none() {
        check_input(bytes)?;
        crate::shader_validator::validate_spirv(bytes).map_err(|e| e.to_string())?;
    }
    let module = atrium_spv_frontend::translate(bytes).map_err(|e| e.to_string())?;
    let mut shader = atrium_gir::build::build(&module, 0).map_err(|e| format!("GIR: {e:?}"))?;
    atrium_gir::passes::optimize(&mut shader);
    if shader.stage != Stage::Compute
        || shader.name != "main"
        || shader.local_size != local_size
        || shader.buffers != [(0, 0)]
        || shader.push_bytes != 0
        || shader.workgroup_bytes != 0
    {
        return Err("unsupported native compute resources".into());
    }
    let access = match retained {
        Some(stage) => Access::Retained(stage),
        None => Access::Store(store_footprint(&shader)?),
    };
    let binary = atrium_rdna4_compiler::compile(&shader).map_err(|e| format!("RDNA4: {e:?}"))?;
    let expected_user_sgprs = 2 + 3 * u8::from(binary.abi.num_workgroups);
    if binary.abi.user_sgprs() != expected_user_sgprs
        || (retained.is_none() && binary.scratch_dwords != 0)
    {
        return Err("unsupported native dispatch ABI".into());
    }
    let machine: Vec<u8> = binary.code.into_iter().flat_map(u32::to_le_bytes).collect();
    let header = CodeHeader {
        code_bytes: u32::try_from(machine.len()).map_err(|_| "native shader too large")?,
        vgprs: binary.vgprs,
        user_sgprs: u32::from(binary.abi.user_sgprs()),
        lds_bytes: 0,
        scratch_dwords: binary.scratch_dwords,
        threads: binary.local_size,
        wave32: true,
    };
    Ok(Kernel {
        code: header.encode(&machine),
        access,
        num_workgroups: binary.abi.num_workgroups,
    })
}

fn store_footprint(shader: &atrium_gir::Function) -> Result<u64, String> {
    let mut constants = HashMap::new();
    let mut nwg_vectors = HashSet::new();
    let mut nwg_scalars = HashSet::new();
    let mut end_byte = 0;
    for node in &shader.body {
        let Node::Inst(inst) = node else {
            return Err("native compute requires straight-line stores".into());
        };
        match (inst.result, &inst.op) {
            (Some(id), Op::Const(value)) if shader.ty(id) == Ty::I32 => {
                constants.insert(id, *value);
            }
            (Some(id), Op::Builtin(atrium_gir::Builtin::NumWorkgroups)) => {
                nwg_vectors.insert(id);
            }
            (Some(id), Op::Extract(vec_id, 0..=2)) if nwg_vectors.contains(vec_id) => {
                nwg_scalars.insert(id);
            }
            (None, Op::Store(Space::Buffer { set: 0, binding: 0 }, offset, value))
                if constants.contains_key(value) || nwg_scalars.contains(value) =>
            {
                let offset = *constants
                    .get(offset)
                    .ok_or("dynamic native store address")?;
                if offset % 4 != 0 {
                    return Err("unaligned native store".into());
                }
                end_byte = end_byte.max(u64::from(offset) + 4);
            }
            (None, Op::Return) => {}
            _ => return Err("unsupported operation in native scalar-store shader".into()),
        }
    }
    if end_byte == 0 {
        return Err("native shader has no storage writes".into());
    }
    Ok(end_byte)
}
