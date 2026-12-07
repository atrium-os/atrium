//! Wave 20A: Vulkan Memory Model capabilities + OpMemoryBarrier / MakePointer* semantics.

use atrium_spv_frontend::translate;
use atrium_spv_ir::Op;

fn build_vmm_cs() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryAccess, MemoryModel, MemorySemantics, Scope, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::VulkanMemoryModel);
    b.capability(Capability::VulkanMemoryModelDeviceScope);
    b.memory_model(AddressingModel::Logical, MemoryModel::Vulkan);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let rarr = b.type_runtime_array(u32_ty);
    b.decorate(rarr, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let ssbo_struct = b.type_struct(vec![rarr]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let ptr_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c_scope_dev = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_sem = b.constant_bit32(
        u32_ty,
        (MemorySemantics::ACQUIRE_RELEASE | MemorySemantics::OUTPUT_MEMORY).bits(),
    );

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let idx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let p_in = b.access_chain(ptr_u32, None, ssbo, vec![c0, idx]).unwrap();
    let val = b
        .load(
            u32_ty,
            None,
            p_in,
            Some(MemoryAccess::MAKE_POINTER_VISIBLE | MemoryAccess::NON_PRIVATE_POINTER),
            vec![Operand::IdScope(c_scope_dev)],
        )
        .unwrap();
    b.memory_barrier(c_scope_dev, c_sem).unwrap();
    let sum = b.i_add(u32_ty, None, val, c1).unwrap();
    let p_out = b.access_chain(ptr_u32, None, ssbo, vec![c0, idx]).unwrap();
    b.store(
        p_out,
        sum,
        Some(MemoryAccess::MAKE_POINTER_AVAILABLE | MemoryAccess::NON_PRIVATE_POINTER),
        vec![Operand::IdScope(c_scope_dev)],
    )
    .unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![ssbo, gid_var]);
    b.execution_mode(main, ExecutionMode::LocalSize, [32u32, 1, 1]);
    b.module()
        .assemble()
        .into_iter()
        .flat_map(|w| w.to_le_bytes())
        .collect()
}

#[test]
fn frontend_accepts_vulkan_memory_model_and_emits_memory_barriers() {
    let spv = build_vmm_cs();
    let module = translate(&spv).expect("VulkanMemoryModel shader should translate");
    let f = &module.functions[0];
    let mem_barriers = f
        .blocks
        .iter()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|i| matches!(i.op, Op::MemoryBarrier))
        .count();
    let exec_barriers = f
        .blocks
        .iter()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|i| matches!(i.op, Op::Barrier))
        .count();
    assert_eq!(exec_barriers, 0);
    // Load(MakePointerVisible) + OpMemoryBarrier + Store(MakePointerAvailable) => >= 3
    assert!(
        mem_barriers >= 3,
        "expected >= 3 Op::MemoryBarrier ops (visible load + explicit barrier + available store), got {mem_barriers}"
    );
}

#[test]
fn frontend_accepts_spirv16_execution_mode_id_local_size_id() {
    use rspirv::binary::Assemble;
    use rspirv::dr::Builder;
    use rspirv::spirv::{AddressingModel, Capability, ExecutionMode, ExecutionModel, FunctionControl, MemoryModel};

    let mut b = Builder::new();
    b.set_version(1, 6);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let void_fn = b.type_function(void, vec![]);
    let cx = b.constant_bit32(u32_ty, 8);
    let cy = b.constant_bit32(u32_ty, 4);
    let cz = b.constant_bit32(u32_ty, 1);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![]);
    b.execution_mode_id(main, ExecutionMode::LocalSizeId, [cx, cy, cz]);

    let spv: Vec<u8> = b.module().assemble().into_iter().flat_map(|w| w.to_le_bytes()).collect();
    let module = translate(&spv).expect("SPIR-V 1.6 LocalSizeId should translate");
    assert_eq!(module.functions[0].local_size, Some((8, 4, 1)));
}
