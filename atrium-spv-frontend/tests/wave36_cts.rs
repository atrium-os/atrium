use atrium_spv_frontend::{translate, translate_with_options, Options as SpvOptions};
use atrium_spv_ir::{Op, SubgroupOp, Type, VecElement};
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl, MemoryModel,
    Scope, StorageClass,
};

#[test]
fn wave36_access_chain_const_null_int_index_and_reject_float_null() {
    let build_spv = |use_float_null: bool| {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let u32_t = b.type_int(32, 0);
        let f32_t = b.type_float(32, None);
        let fn_t = b.type_function(void, []);

        let st = b.type_struct([u32_t, u32_t]);
        b.decorate(st, Decoration::Block, []);
        b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        b.member_decorate(st, 1, Decoration::Offset, [Operand::LiteralBit32(4)]);
        let p_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
        let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
        let ssbo = b.variable(p_st, None, StorageClass::StorageBuffer, None);
        b.decorate(ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

        let null_u32 = b.constant_null(u32_t);
        let null_f32 = b.constant_null(f32_t);
        let idx = if use_float_null { null_f32 } else { null_u32 };

        let main = b
            .begin_function(void, None, FunctionControl::NONE, fn_t)
            .unwrap();
        b.begin_block(None).unwrap();
        let ptr = b.access_chain(p_u32, None, ssbo, [idx]).unwrap();
        let v = b.load(u32_t, None, ptr, None, []).unwrap();
        b.store(ptr, v, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, main, "main", []);

        let words = b.module().assemble();
        words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>()
    };

    let m = translate(&build_spv(false)).expect("Null uint index in AccessChain must succeed");
    let f = &m.functions[0];
    assert!(f.blocks[&f.entry_block]
        .insts
        .iter()
        .any(|i| matches!(i.op, Op::Load { .. })));

    let err = translate(&build_spv(true)).expect_err("Null float index must be rejected");
    assert!(
        err.to_string().contains("scalar integer type"),
        "unexpected error: {err}"
    );
}

#[test]
fn wave36_composite_construct_array_store_and_dynamic_load() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let vec4_t = b.type_vector(f32_t, 4);
    let c4 = b.constant_bit32(u32_t, 4);
    let arr_t = b.type_array(vec4_t, c4);
    let fn_t = b.type_function(void, []);

    let p_func_arr = b.type_pointer(None, StorageClass::Function, arr_t);
    let p_func_vec4 = b.type_pointer(None, StorageClass::Function, vec4_t);
    let p_in_vec4 = b.type_pointer(None, StorageClass::Input, vec4_t);
    let p_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4_t);

    let pc_st = b.type_struct([u32_t]);
    b.decorate(pc_st, Decoration::Block, []);
    b.member_decorate(pc_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_pc_st = b.type_pointer(None, StorageClass::PushConstant, pc_st);
    let p_pc_u32 = b.type_pointer(None, StorageClass::PushConstant, u32_t);
    let pc = b.variable(p_pc_st, None, StorageClass::PushConstant, None);

    let in0 = b.variable(p_in_vec4, None, StorageClass::Input, None);
    b.decorate(in0, Decoration::Location, [Operand::LiteralBit32(0)]);
    let out0 = b.variable(p_out_vec4, None, StorageClass::Output, None);
    b.decorate(out0, Decoration::Location, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let main = b
        .begin_function(void, None, FunctionControl::NONE, fn_t)
        .unwrap();
    b.begin_block(None).unwrap();
    let arr_var = b.variable(p_func_arr, None, StorageClass::Function, None);
    let v0 = b.load(vec4_t, None, in0, None, []).unwrap();
    let arr_ssa = b
        .composite_construct(arr_t, None, [v0, v0, v0, v0])
        .unwrap();
    b.store(arr_var, arr_ssa, None, []).unwrap();
    let p_idx = b.access_chain(p_pc_u32, None, pc, [c0]).unwrap();
    let idx = b.load(u32_t, None, p_idx, None, []).unwrap();
    let p_elem = b.access_chain(p_func_vec4, None, arr_var, [idx]).unwrap();
    let picked = b.load(vec4_t, None, p_elem, None, []).unwrap();
    b.store(out0, picked, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", [in0, out0]);

    let words = b.module().assemble();
    let spv: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let m = translate(&spv).expect("CompositeConstruct on OpTypeArray must translate");
    let f = &m.functions[0];
    let store_count = f.blocks[&f.entry_block]
        .insts
        .iter()
        .filter(|i| matches!(i.op, Op::Store { .. }))
        .count();
    assert!(
        store_count >= 5,
        "expected 4 element stores into Function array + 1 output store, got {store_count}"
    );
}

#[test]
fn wave36_i64vec4_broadcast_and_compare_translates() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::Int64);
    b.capability(Capability::GroupNonUniform);
    b.capability(Capability::GroupNonUniformBallot);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let i64_t = b.type_int(64, 1);
    let i64v4 = b.type_vector(i64_t, 4);
    let bvec4 = b.type_vector(bool_t, 4);
    let fn_t = b.type_function(void, []);

    let ssbo_st = b.type_struct([i64v4, u32_t]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(ssbo_st, 1, Decoration::Offset, [Operand::LiteralBit32(32)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let p_i64v4 = b.type_pointer(None, StorageClass::StorageBuffer, i64v4);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let ssbo = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_sgid = b.type_pointer(None, StorageClass::Input, u32_t);
    let sgid = b.variable(p_sgid, None, StorageClass::Input, None);
    b.decorate(
        sgid,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::SubgroupLocalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let c_sg = b.constant_bit32(u32_t, Scope::Subgroup as u32);
    let c_null = b.constant_null(i64v4);

    let main = b
        .begin_function(void, None, FunctionControl::NONE, fn_t)
        .unwrap();
    b.begin_block(None).unwrap();
    let lane = b.load(u32_t, None, sgid, None, []).unwrap();
    let p_vec = b.access_chain(p_i64v4, None, ssbo, [c0]).unwrap();
    let v = b.load(i64v4, None, p_vec, None, []).unwrap();
    let bc = b
        .group_non_uniform_broadcast(i64v4, None, c_sg, v, lane)
        .unwrap();
    let cmp = b.i_not_equal(bvec4, None, bc, c_null).unwrap();
    let any_ne = b.any(bool_t, None, cmp).unwrap();
    let out_u = b.select(u32_t, None, any_ne, c1, c0).unwrap();
    let p_out = b.access_chain(p_u32, None, ssbo, [c1]).unwrap();
    b.store(p_out, out_u, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", [sgid]);

    let words = b.module().assemble();
    let spv: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let opts = SpvOptions {
        native_subgroups: true,
        ..Default::default()
    };
    let m = translate_with_options(&spv, &opts).expect("i64vec4 broadcast + cmp must translate");
    let f = &m.functions[0];
    let has_broadcast = f.blocks[&f.entry_block].insts.iter().any(|i| {
        matches!(
            &i.op,
            Op::Subgroup {
                op: SubgroupOp::Broadcast,
                ..
            }
        ) && i
            .result
            .as_ref()
            .is_some_and(|r| r.ty == Type::Vec4(VecElement::I64))
    });
    assert!(has_broadcast, "expected Vec4(I64) Broadcast in IR");
}
