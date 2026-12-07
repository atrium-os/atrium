//! Frontend recognises an OpAccessChain whose last index is
//! non-constant + steps into a RuntimeArray member, and
//! emits an Op::PtrOffsetDynamic following the constant-
//! prefix Op::AccessChain.

use atrium_spv_frontend::translate;
use atrium_spv_ir::Op;

fn build_dynamic_ssbo_write_cs() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode,
        ExecutionModel, FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void   = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let uvec3  = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);
    // RuntimeArray<u32> + struct { RuntimeArray<u32> data; }
    let rt_arr = b.type_runtime_array(u32_ty);
    b.decorate(rt_arr, Decoration::ArrayStride,
        vec![rspirv::dr::Operand::LiteralBit32(4)]);
    let ssbo_struct = b.type_struct(vec![rt_arr]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let ptr_ssbo_struct = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_ssbo_u32    = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let ssbo_var = b.variable(ptr_ssbo_struct, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_var, Decoration::DescriptorSet,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(ssbo_var, Decoration::Binding,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn,
        vec![rspirv::dr::Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);
    let c_zero = b.constant_bit32(u32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let gid_x = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    // ssbo.data[gid_x] = gid_x
    let dst = b.access_chain(ptr_ssbo_u32, None, ssbo_var,
        vec![c_zero, gid_x]).unwrap();
    b.store(dst, gid_x, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main",
        vec![gid_var, ssbo_var]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

#[test]
fn frontend_emits_ptr_offset_dynamic_for_runtime_array_index() {
    let spv = build_dynamic_ssbo_write_cs();
    let module = translate(&spv).expect("frontend should accept dynamic SSBO index");
    assert_eq!(module.functions.len(), 1);
    let func = &module.functions[0];
    let entry = func.blocks.get(&func.entry_block).expect("entry block");

    let mut saw_access_chain = false;
    let mut saw_ptr_offset_dynamic = false;
    let mut stride: u32 = 0;
    for inst in &entry.insts {
        match &inst.op {
            Op::AccessChain { byte_offset, .. } => {
                assert_eq!(*byte_offset, 0,
                    "constant prefix should be 0 (member 0 of the SSBO struct)");
                saw_access_chain = true;
            }
            Op::PtrOffsetDynamic { stride: s, .. } => {
                saw_ptr_offset_dynamic = true;
                stride = *s;
            }
            _ => {}
        }
    }
    assert!(saw_access_chain, "expected constant-prefix Op::AccessChain");
    assert!(saw_ptr_offset_dynamic, "expected Op::PtrOffsetDynamic for ssbo.data[gid_x]");
    assert_eq!(stride, 4, "u32 element stride should be 4");
}

#[test]
fn frontend_supports_constant_composite_array_stored_to_function_var_and_indexed_by_instance() {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let u32_ty = b.type_int(32, 0);
    let vec2_ty = b.type_vector(f32_ty, 2);
    let vec4_ty = b.type_vector(f32_ty, 4);
    let c6 = b.constant_bit32(u32_ty, 6);
    let arr_ty = b.type_array(vec2_ty, c6);
    let ptr_fn_arr = b.type_pointer(None, StorageClass::Function, arr_ty);
    let ptr_fn_vec2 = b.type_pointer(None, StorageClass::Function, vec2_ty);
    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32_ty);
    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4_ty);
    let void_fn = b.type_function(void, vec![]);

    let inst_idx_var = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(
        inst_idx_var,
        Decoration::BuiltIn,
        vec![rspirv::dr::Operand::BuiltIn(BuiltIn::InstanceIndex)],
    );
    let pos_out = b.variable(ptr_out_vec4, None, StorageClass::Output, None);
    b.decorate(
        pos_out,
        Decoration::BuiltIn,
        vec![rspirv::dr::Operand::BuiltIn(BuiltIn::Position)],
    );

    let c0 = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let c1 = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let mut pairs = Vec::with_capacity(6);
    for k in 0..6 {
        let fx = b.constant_bit32(f32_ty, (0.1f32 * k as f32).to_bits());
        let fy = b.constant_bit32(f32_ty, (-0.1f32 * k as f32).to_bits());
        pairs.push(b.constant_composite(vec2_ty, [fx, fy]));
    }
    let arr_const = b.constant_composite(arr_ty, pairs);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let arr_var = b.variable(ptr_fn_arr, None, StorageClass::Function, None);
    b.store(arr_var, arr_const, None, vec![]).unwrap();
    let idx = b.load(i32_ty, None, inst_idx_var, None, vec![]).unwrap();
    let elem_ptr = b.access_chain(ptr_fn_vec2, None, arr_var, vec![idx]).unwrap();
    let elem = b.load(vec2_ty, None, elem_ptr, None, vec![]).unwrap();
    let ex = b.composite_extract(f32_ty, None, elem, vec![0]).unwrap();
    let ey = b.composite_extract(f32_ty, None, elem, vec![1]).unwrap();
    let pos = b.composite_construct(vec4_ty, None, vec![ex, ey, c0, c1]).unwrap();
    b.store(pos_out, pos, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![inst_idx_var, pos_out]);

    let words: Vec<u32> = b.module().assemble();
    let bytes: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    let module = translate(&bytes).expect("frontend should lower OpConstantComposite of OpTypeArray");
    let func = &module.functions[0];
    let entry = func.blocks.get(&func.entry_block).expect("entry block");
    let store_count = entry
        .insts
        .iter()
        .filter(|i| matches!(i.op, Op::Store { .. }))
        .count();
    assert!(store_count >= 7, "expected 6 element stores + 1 output store, got {store_count}");
    assert!(
        entry
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::PtrOffsetDynamic { stride: 8, .. })),
        "expected dynamic indexing into vec2[6] with stride 8"
    );
}
