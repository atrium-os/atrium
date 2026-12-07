//! Frontend tests for Shader Int8/Int16 + 8/16-bit storage, integer dot product,
//! TerminateInvocation, ZeroInitializeWorkgroupMemory, and Vertex SSBO stores/atomics.

use atrium_spv_frontend::{translate, translate_with_options, Options};
use atrium_spv_ir::{IntDotKind, IntKind, Op, ShaderStage, Type, VecElement};
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
    FunctionControl, MemoryModel, MemorySemantics, PackedVectorFormat, Scope, StorageClass,
};

fn assemble_bytes(b: rspirv::dr::Builder) -> Vec<u8> {
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn frontend_int8_int16_storage_arith_bitcast_and_terminate() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_8bit_storage");
    b.extension("SPV_KHR_16bit_storage");
    b.extension("SPV_KHR_integer_dot_product");
    b.extension("SPV_KHR_terminate_invocation");
    b.extension("SPV_KHR_zero_initialize_workgroup_memory");
    b.capability(Capability::Shader);
    b.capability(Capability::Int8);
    b.capability(Capability::Int16);
    b.capability(Capability::StorageBuffer8BitAccess);
    b.capability(Capability::UniformAndStorageBuffer8BitAccess);
    b.capability(Capability::UniformAndStorageBuffer16BitAccess);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u8_ty = b.type_int(8, 0);
    let i8_ty = b.type_int(8, 1);
    let u16_ty = b.type_int(16, 0);
    let i16_ty = b.type_int(16, 1);
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let u8v4 = b.type_vector(u8_ty, 4);
    let i16v2 = b.type_vector(i16_ty, 2);
    let fvec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    // Tightly packed 1-byte SSBO and 2-byte UBO.
    let rarr_u8 = b.type_runtime_array(u8_ty);
    b.decorate(rarr_u8, Decoration::ArrayStride, vec![Operand::LiteralBit32(1)]);
    let ssbo_struct = b.type_struct(vec![rarr_u8]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_ssbo_u8 = b.type_pointer(None, StorageClass::StorageBuffer, u8_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let c4 = b.constant_bit32(u32_ty, 4);
    let arr_i16 = b.type_array(i16_ty, c4);
    b.decorate(arr_i16, Decoration::ArrayStride, vec![Operand::LiteralBit32(2)]);
    let ubo_struct = b.type_struct(vec![arr_i16]);
    b.decorate(ubo_struct, Decoration::Block, vec![]);
    b.member_decorate(ubo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ubo = b.type_pointer(None, StorageClass::Uniform, ubo_struct);
    let ptr_ubo_i16 = b.type_pointer(None, StorageClass::Uniform, i16_ty);
    let ubo = b.variable(ptr_ubo, None, StorageClass::Uniform, None);
    b.decorate(ubo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ubo, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, fvec4);
    let out_color = b.variable(ptr_out_vec4, None, StorageClass::Output, None);
    b.decorate(out_color, Decoration::Location, vec![Operand::LiteralBit32(0)]);

    let c0_u32 = b.constant_bit32(u32_ty, 0);
    let c1_u32 = b.constant_bit32(u32_ty, 1);
    let c2_u32 = b.constant_bit32(u32_ty, 2);
    let c3_u32 = b.constant_bit32(u32_ty, 3);
    let c_u8 = b.constant_bit32(u8_ty, 0xfeu32);
    let c_i8 = b.constant_bit32(i8_ty, 0xfbu32); // -5
    let c_u16 = b.constant_bit32(u16_ty, 0x0123u32);
    let c_i16 = b.constant_bit32(i16_ty, 0xfff0u32); // -16
    let c_zero_u8 = b.constant_bit32(u8_ty, 0);
    let c_one_f = b.constant_bit32(f32_ty, 1.0f32.to_bits());

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    let entry_blk = b.begin_block(None).unwrap();

    let p0 = b.access_chain(ptr_ssbo_u8, None, ssbo, vec![c0_u32, c0_u32]).unwrap();
    let ld0 = b.load(u8_ty, None, p0, None, vec![]).unwrap();
    let is_zero = b.i_equal(bool_ty, None, ld0, c_zero_u8).unwrap();

    let then_blk = b.id();
    let merge_blk = b.id();
    b.selection_merge(merge_blk, rspirv::spirv::SelectionControl::NONE).unwrap();
    b.branch_conditional(is_zero, then_blk, merge_blk, vec![]).unwrap();

    b.begin_block(Some(then_blk)).unwrap();
    b.terminate_invocation().unwrap();

    b.begin_block(Some(merge_blk)).unwrap();
    let pu1 = b.access_chain(ptr_ubo_i16, None, ubo, vec![c0_u32, c1_u32]).unwrap();
    let ubo_val = b.load(i16_ty, None, pu1, None, vec![]).unwrap();
    let ld0_s = b.bitcast(i8_ty, None, ld0).unwrap();
    let sum_i8 = b.i_add(i8_ty, None, ld0_s, c_i8).unwrap();
    let ext_i16 = b.s_convert(i16_ty, None, sum_i8).unwrap();
    let mul_i16 = b.i_mul(i16_ty, None, ext_i16, ubo_val).unwrap();
    let _div_i16 = b.s_div(i16_ty, None, mul_i16, c_i16).unwrap();
    let _rem_i16 = b.s_rem(i16_ty, None, mul_i16, c_i16).unwrap();
    let as_f = b.convert_s_to_f(f32_ty, None, _div_i16).unwrap();
    let back_u8 = b.convert_f_to_u(u8_ty, None, as_f).unwrap();
    let _zext_u16 = b.u_convert(u16_ty, None, back_u8).unwrap();
    let _sum_u16 = b.i_add(u16_ty, None, _zext_u16, c_u16).unwrap();
    let _trunc_u8 = b.u_convert(u8_ty, None, _sum_u16).unwrap();
    let v4 = b.composite_construct(u8v4, None, vec![ld0, c_u8, back_u8, _trunc_u8]).unwrap();
    let packed32 = b.bitcast(u32_ty, None, v4).unwrap();
    let v2 = b.bitcast(i16v2, None, packed32).unwrap();
    let lo16 = b.composite_extract(i16_ty, None, v2, vec![0]).unwrap();
    let lo32 = b.s_convert(i32_ty, None, lo16).unwrap();
    let _f = b.convert_s_to_f(f32_ty, None, lo32).unwrap();
    let p1 = b.access_chain(ptr_ssbo_u8, None, ssbo, vec![c0_u32, c1_u32]).unwrap();
    b.store(p1, _trunc_u8, None, vec![]).unwrap();
    let p2 = b.access_chain(ptr_ssbo_u8, None, ssbo, vec![c0_u32, c2_u32]).unwrap();
    b.store(p2, c_u8, None, vec![]).unwrap();
    let p3 = b.access_chain(ptr_ssbo_u8, None, ssbo, vec![c0_u32, c3_u32]).unwrap();
    b.store(p3, c_zero_u8, None, vec![]).unwrap();
    let rgba = b.composite_construct(fvec4, None, vec![_f, c_one_f, c_one_f, c_one_f]).unwrap();
    b.store(out_color, rgba, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", vec![out_color]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let _ = entry_blk;

    let spv = assemble_bytes(b);
    let m = translate(&spv).expect("translate 8/16-bit + terminate_invocation");
    assert_eq!(m.entry_points[0].stage, ShaderStage::Fragment);
    let m_sub = translate_with_options(
        &spv,
        &Options { native_subgroups: true, ..Options::default() },
    )
    .expect("translate_with_options native_subgroups");
    let ops: Vec<&Op> = m_sub.functions[0]
        .blocks
        .values()
        .flat_map(|blk| blk.insts.iter().map(|i| &i.op))
        .collect();
    assert!(ops.iter().any(|op| matches!(op, Op::Discard)));
    assert!(ops.iter().any(|op| matches!(op, Op::ConstInt { kind: IntKind::U8, value: 0xfe })));
    assert!(ops.iter().any(|op| matches!(op, Op::ConstInt { kind: IntKind::I16, .. })));
    assert!(ops.iter().any(|op| matches!(op, Op::Bitcast(v, _) if v.ty == Type::Vec4(VecElement::U8) || v.ty == Type::U32)));
}

#[test]
fn frontend_integer_dot_product_all_variants() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_integer_dot_product");
    b.capability(Capability::Shader);
    b.capability(Capability::Int8);
    b.capability(Capability::DotProduct);
    b.capability(Capability::DotProductInputAll);
    b.capability(Capability::DotProductInput4x8Bit);
    b.capability(Capability::DotProductInput4x8BitPacked);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i8_ty = b.type_int(8, 1);
    let u8_ty = b.type_int(8, 0);
    let i32_ty = b.type_int(32, 1);
    let u32_ty = b.type_int(32, 0);
    let i8v4 = b.type_vector(i8_ty, 4);
    let u8v4 = b.type_vector(u8_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let rarr_u32 = b.type_runtime_array(u32_ty);
    b.decorate(rarr_u32, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let ssbo_struct = b.type_struct(vec![rarr_u32]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let c6 = b.constant_bit32(u32_ty, 6);
    let wg_arr = b.type_array(u8_ty, c6);
    let ptr_wg = b.type_pointer(None, StorageClass::Workgroup, wg_arr);
    let _wg = b.variable(ptr_wg, None, StorageClass::Workgroup, None);

    let c0 = b.constant_bit32(u32_ty, 0);
    let ca_i8 = b.constant_bit32(i8_ty, 0xfcu32); // -4
    let cb_u8 = b.constant_bit32(u8_ty, 3);
    let va_i8 = b.constant_composite(i8v4, vec![ca_i8, ca_i8, ca_i8, ca_i8]);
    let vb_u8 = b.constant_composite(u8v4, vec![cb_u8, cb_u8, cb_u8, cb_u8]);
    let acc_i32 = b.constant_bit32(i32_ty, 100);
    let acc_u32 = b.constant_bit32(u32_ty, 200);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let p0 = b.access_chain(ptr_u32, None, ssbo, vec![c0, c0]).unwrap();
    let pk_u = b.load(u32_ty, None, p0, None, vec![]).unwrap();
    let pk_i = b.bitcast(i32_ty, None, pk_u).unwrap();

    let d_s_vec = b.s_dot(i32_ty, None, va_i8, va_i8, None).unwrap();
    let d_u_vec = b.u_dot(u32_ty, None, vb_u8, vb_u8, None).unwrap();
    let d_su_vec = b.su_dot(i32_ty, None, va_i8, vb_u8, None).unwrap();
    let d_s_sat = b
        .s_dot_acc_sat(i32_ty, None, pk_i, pk_i, acc_i32, Some(PackedVectorFormat::PackedVectorFormat4x8Bit))
        .unwrap();
    let d_u_sat = b
        .u_dot_acc_sat(u32_ty, None, pk_u, pk_u, acc_u32, Some(PackedVectorFormat::PackedVectorFormat4x8Bit))
        .unwrap();
    let d_su_sat = b
        .su_dot_acc_sat(i32_ty, None, pk_i, pk_u, acc_i32, Some(PackedVectorFormat::PackedVectorFormat4x8Bit))
        .unwrap();

    let s1 = b.i_add(i32_ty, None, d_s_vec, d_su_vec).unwrap();
    let s2 = b.i_add(i32_ty, None, d_s_sat, d_su_sat).unwrap();
    let s3 = b.i_add(i32_ty, None, s1, s2).unwrap();
    let s3u = b.bitcast(u32_ty, None, s3).unwrap();
    let s4u = b.i_add(u32_ty, None, s3u, d_u_vec).unwrap();
    let out = b.i_add(u32_ty, None, s4u, d_u_sat).unwrap();
    b.store(p0, out, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![]);
    b.execution_mode(main, ExecutionMode::LocalSize, vec![4, 1, 1]);

    let m = translate(&assemble_bytes(b)).expect("translate dot product ops");
    let f = &m.functions[0];
    assert_eq!(f.workgroup_size, 6);
    let dots: Vec<(IntDotKind, bool, bool)> = f
        .blocks
        .values()
        .flat_map(|blk| blk.insts.iter())
        .filter_map(|i| match i.op {
            Op::IntDot { kind, ref acc, packed, .. } => Some((kind, acc.is_some(), packed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        dots,
        vec![
            (IntDotKind::Signed, false, false),
            (IntDotKind::Unsigned, false, false),
            (IntDotKind::SignedUnsigned, false, false),
            (IntDotKind::Signed, true, true),
            (IntDotKind::Unsigned, true, true),
            (IntDotKind::SignedUnsigned, true, true),
        ]
    );
}

#[test]
fn frontend_vertex_allows_ssbo_store_and_atomic() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let f32_ty = b.type_float(32, None);
    let fvec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let rarr_u32 = b.type_runtime_array(u32_ty);
    b.decorate(rarr_u32, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let ssbo_struct = b.type_struct(vec![rarr_u32]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let ptr_out = b.type_pointer(None, StorageClass::Output, fvec4);
    let pos_out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(pos_out, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c_scope = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_sem = b.constant_bit32(u32_ty, MemorySemantics::empty().bits());
    let f0 = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let f1 = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let pos = b.constant_composite(fvec4, vec![f0, f0, f0, f1]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let p0 = b.access_chain(ptr_u32, None, ssbo, vec![c0, c0]).unwrap();
    let prev = b.atomic_i_add(u32_ty, None, p0, c_scope, c_sem, c1).unwrap();
    let p1 = b.access_chain(ptr_u32, None, ssbo, vec![c0, c1]).unwrap();
    b.store(p1, prev, None, vec![]).unwrap();
    b.store(pos_out, pos, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Vertex, main, "main", vec![pos_out]);

    let m = translate(&assemble_bytes(b)).expect("translate VS with SSBO atomic + store");
    assert_eq!(m.entry_points[0].stage, ShaderStage::Vertex);
}

#[test]
fn frontend_subgroup_ballot_extract_vector_bitcount_and_spec_workgroup_array() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::GroupNonUniform);
    b.capability(Capability::GroupNonUniformBallot);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_ty, 3);
    let uvec4 = b.type_vector(u32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    // SpecConstant WorkgroupSize (4, 2, 1) -> SpecConstantOp IMul 4 * 2 * 1 = 8 u32s = 32 bytes.
    let sc_x = b.spec_constant_bit32(u32_ty, 1);
    let sc_y = b.spec_constant_bit32(u32_ty, 1);
    let sc_z = b.spec_constant_bit32(u32_ty, 1);
    b.decorate(sc_x, Decoration::SpecId, vec![Operand::LiteralBit32(0)]);
    b.decorate(sc_y, Decoration::SpecId, vec![Operand::LiteralBit32(1)]);
    b.decorate(sc_z, Decoration::SpecId, vec![Operand::LiteralBit32(2)]);
    let wg_size = b.spec_constant_composite(uvec3, vec![sc_x, sc_y, sc_z]);
    b.decorate(wg_size, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::WorkgroupSize)]);
    let push_spec_op = |b: &mut rspirv::dr::Builder,
                        sub_op: rspirv::spirv::Op,
                        extra: Vec<Operand>|
     -> u32 {
        let id = b.spec_constant_op(u32_ty, sub_op);
        let inst = b.module_mut().types_global_values.last_mut().unwrap();
        inst.operands.extend(extra);
        id
    };
    let wg_x = push_spec_op(&mut b, rspirv::spirv::Op::CompositeExtract, vec![Operand::IdRef(wg_size), Operand::LiteralBit32(0)]);
    let wg_y = push_spec_op(&mut b, rspirv::spirv::Op::CompositeExtract, vec![Operand::IdRef(wg_size), Operand::LiteralBit32(1)]);
    let wg_xy = push_spec_op(&mut b, rspirv::spirv::Op::IMul, vec![Operand::IdRef(wg_x), Operand::IdRef(wg_y)]);
    let wg_z = push_spec_op(&mut b, rspirv::spirv::Op::CompositeExtract, vec![Operand::IdRef(wg_size), Operand::LiteralBit32(2)]);
    let wg_total = push_spec_op(&mut b, rspirv::spirv::Op::IMul, vec![Operand::IdRef(wg_xy), Operand::IdRef(wg_z)]);

    let wg_arr = b.type_array(u32_ty, wg_total);
    let ptr_wg = b.type_pointer(None, StorageClass::Workgroup, wg_arr);
    let ptr_wg_u32 = b.type_pointer(None, StorageClass::Workgroup, u32_ty);
    let wg_var = b.variable(ptr_wg, None, StorageClass::Workgroup, None);

    let rarr_u32 = b.type_runtime_array(u32_ty);
    b.decorate(rarr_u32, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let ssbo_struct = b.type_struct(vec![rarr_u32]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c_sub = b.constant_bit32(u32_ty, Scope::Subgroup as u32);
    let c_true = b.constant_true(bool_ty);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let ballot = b.group_non_uniform_ballot(uvec4, None, c_sub, c_true).unwrap();
    let bit_ok = b.group_non_uniform_ballot_bit_extract(bool_ty, None, c_sub, ballot, c0).unwrap();
    let inv_ok = b.group_non_uniform_inverse_ballot(bool_ty, None, c_sub, ballot).unwrap();
    let bits = b.bit_count(uvec4, None, ballot).unwrap();
    let bx = b.composite_extract(u32_ty, None, bits, vec![0]).unwrap();
    let both = b.logical_and(bool_ty, None, bit_ok, inv_ok).unwrap();
    let flag = b.select(u32_ty, None, both, c1, c0).unwrap();
    let sum = b.i_add(u32_ty, None, bx, flag).unwrap();
    let p_wg = b.access_chain(ptr_wg_u32, None, wg_var, vec![c0]).unwrap();
    b.store(p_wg, sum, None, vec![]).unwrap();
    let p0 = b.access_chain(ptr_ssbo_u32, None, ssbo, vec![c0, c0]).unwrap();
    b.store(p0, sum, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![]);

    let mut opts = Options { native_subgroups: true, ..Options::default() };
    opts.spec_overrides.insert(0, 4);
    opts.spec_overrides.insert(1, 2);
    opts.spec_overrides.insert(2, 1);
    let spv = assemble_bytes(b);
    let m_native = translate_with_options(&spv, &opts).expect("native subgroup translate");
    assert_eq!(m_native.functions[0].workgroup_size, 32);
    assert_eq!(m_native.functions[0].local_size, Some((4, 2, 1)));
    assert!(m_native.functions[0].blocks.values().any(|blk| {
        blk.insts.iter().any(|i| matches!(i.op, Op::LoadBuiltin(atrium_spv_ir::BuiltinKind::SubgroupLocalInvocationId)))
    }));

    let mut opts_s1 = Options::default();
    opts_s1.spec_overrides.insert(0, 4);
    opts_s1.spec_overrides.insert(1, 2);
    opts_s1.spec_overrides.insert(2, 1);
    let m_s1 = translate_with_options(&spv, &opts_s1).expect("subgroupSize=1 translate");
    assert_eq!(m_s1.functions[0].workgroup_size, 32);
}

#[test]
fn frontend_dynamic_access_chain_with_trailing_vector_component_and_atomic_or() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::GroupNonUniform);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_ty, 3);
    let uvec4 = b.type_vector(u32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let sc_x = b.spec_constant_bit32(u32_ty, 1);
    let sc_y = b.spec_constant_bit32(u32_ty, 1);
    let sc_z = b.spec_constant_bit32(u32_ty, 1);
    b.decorate(sc_x, Decoration::SpecId, vec![Operand::LiteralBit32(0)]);
    b.decorate(sc_y, Decoration::SpecId, vec![Operand::LiteralBit32(1)]);
    b.decorate(sc_z, Decoration::SpecId, vec![Operand::LiteralBit32(2)]);
    let wg_size = b.spec_constant_composite(uvec3, vec![sc_x, sc_y, sc_z]);
    b.decorate(wg_size, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::WorkgroupSize)]);
    let push_spec_op = |b: &mut rspirv::dr::Builder,
                        sub_op: rspirv::spirv::Op,
                        extra: Vec<Operand>|
     -> u32 {
        let id = b.spec_constant_op(u32_ty, sub_op);
        let inst = b.module_mut().types_global_values.last_mut().unwrap();
        inst.operands.extend(extra);
        id
    };
    let wg_x = push_spec_op(&mut b, rspirv::spirv::Op::CompositeExtract, vec![Operand::IdRef(wg_size), Operand::LiteralBit32(0)]);
    let wg_arr = b.type_array(uvec4, wg_x);
    let ptr_wg = b.type_pointer(None, StorageClass::Workgroup, wg_arr);
    let ptr_wg_u32 = b.type_pointer(None, StorageClass::Workgroup, u32_ty);
    let wg_var = b.variable(ptr_wg, None, StorageClass::Workgroup, None);

    let ptr_in_u32 = b.type_pointer(None, StorageClass::Input, u32_ty);
    let sg_id = b.variable(ptr_in_u32, None, StorageClass::Input, None);
    b.decorate(sg_id, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::SubgroupId)]);

    let rarr_u32 = b.type_runtime_array(u32_ty);
    b.decorate(rarr_u32, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let ssbo_struct = b.type_struct(vec![rarr_u32]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c2 = b.constant_bit32(u32_ty, 2);
    let c_sub = b.constant_bit32(u32_ty, Scope::Subgroup as u32);
    let c_dev = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_sem = b.constant_bit32(u32_ty, MemorySemantics::empty().bits());
    let c_mask = b.constant_bit32(u32_ty, 0x4);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let elected = b.group_non_uniform_elect(bool_ty, None, c_sub).unwrap();
    let dyn_idx = b.load(u32_ty, None, sg_id, None, vec![]).unwrap();
    // Dynamic array index followed by constant vector component 2 (+8 bytes).
    let p_wg = b.access_chain(ptr_wg_u32, None, wg_var, vec![dyn_idx, c2]).unwrap();
    let old = b.atomic_or(u32_ty, None, p_wg, c_dev, c_sem, c_mask).unwrap();
    let add = b.select(u32_ty, None, elected, old, c0).unwrap();
    let p0 = b.access_chain(ptr_ssbo_u32, None, ssbo, vec![c0, c0]).unwrap();
    b.store(p0, add, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![sg_id]);
    b.execution_mode(main, ExecutionMode::LocalSize, vec![1, 1, 1]);

    let mut opts = Options { native_subgroups: true, ..Options::default() };
    opts.spec_overrides.insert(0, 4);
    let spv = assemble_bytes(b);
    let m = translate_with_options(&spv, &opts).expect("dynamic array + component translate");
    let insts = &m.functions[0].blocks[&atrium_spv_ir::BlockId(0)].insts;
    assert!(insts.iter().any(|i| matches!(i.op, Op::AccessChain { byte_offset: 8, .. })));
    assert!(insts.iter().any(|i| matches!(i.op, Op::PtrOffsetDynamic { stride: 16, .. })));
    assert!(insts.iter().any(|i| matches!(i.op, Op::AtomicOr { .. })));
}

#[test]
fn frontend_modf_modfstruct_frexp_frexpstruct_scalar_and_vector() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    let glsl = b.ext_inst_import("GLSL.std.450");
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let u32_ty = b.type_int(32, 0);
    let fvec3 = b.type_vector(f32_ty, 3);
    let ivec3 = b.type_vector(i32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let modf_s_ty = b.type_struct(vec![f32_ty, f32_ty]);
    let modf_v3_ty = b.type_struct(vec![fvec3, fvec3]);
    let frexp_v3_ty = b.type_struct(vec![fvec3, ivec3]);
    let ptr_fn_modf_v3 = b.type_pointer(None, StorageClass::Function, modf_v3_ty);
    let ptr_fn_frexp_v3 = b.type_pointer(None, StorageClass::Function, frexp_v3_ty);
    let ptr_fn_f32 = b.type_pointer(None, StorageClass::Function, f32_ty);
    let ptr_fn_fvec3 = b.type_pointer(None, StorageClass::Function, fvec3);
    let ptr_fn_i32 = b.type_pointer(None, StorageClass::Function, i32_ty);
    let ptr_fn_ivec3 = b.type_pointer(None, StorageClass::Function, ivec3);

    let rarr_f32 = b.type_runtime_array(f32_ty);
    b.decorate(rarr_f32, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let ssbo_struct = b.type_struct(vec![rarr_f32]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_ssbo_f32 = b.type_pointer(None, StorageClass::StorageBuffer, f32_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let c0_i = b.constant_bit32(i32_ty, 0);
    let c1_i = b.constant_bit32(i32_ty, 1);
    let c0_u = b.constant_bit32(u32_ty, 0);
    let c_x = b.constant_bit32(f32_ty, (-3.75f32).to_bits());
    let c_v = b.constant_composite(fvec3, vec![c_x, c_x, c_x]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let var_whole_s = b.variable(ptr_fn_f32, None, StorageClass::Function, None);
    let var_exp_s = b.variable(ptr_fn_i32, None, StorageClass::Function, None);
    let var_modf_v3 = b.variable(ptr_fn_modf_v3, None, StorageClass::Function, None);
    let var_frexp_v3 = b.variable(ptr_fn_frexp_v3, None, StorageClass::Function, None);

    // Modf (#35 pointer out-param) + Frexp (#51 pointer out-param)
    let mf = b.ext_inst(f32_ty, None, glsl, 35, vec![Operand::IdRef(c_x), Operand::IdRef(var_whole_s)]).unwrap();
    let fx = b.ext_inst(f32_ty, None, glsl, 51, vec![Operand::IdRef(c_x), Operand::IdRef(var_exp_s)]).unwrap();
    let whole_s = b.load(f32_ty, None, var_whole_s, None, vec![]).unwrap();
    let exp_s = b.load(i32_ty, None, var_exp_s, None, vec![]).unwrap();

    // ModfStruct (#36) scalar + CompositeExtract directly
    let ms = b.ext_inst(modf_s_ty, None, glsl, 36, vec![Operand::IdRef(c_x)]).unwrap();
    let ms0 = b.composite_extract(f32_ty, None, ms, vec![0]).unwrap();

    // ModfStruct (#36) vec3 -> OpStore into struct var + AccessChain load
    let mv = b.ext_inst(modf_v3_ty, None, glsl, 36, vec![Operand::IdRef(c_v)]).unwrap();
    b.store(var_modf_v3, mv, None, vec![]).unwrap();
    let mv_p1 = b.access_chain(ptr_fn_fvec3, None, var_modf_v3, vec![c1_i]).unwrap();
    let mv_w = b.load(fvec3, None, mv_p1, None, vec![]).unwrap();
    let mv_w0 = b.composite_extract(f32_ty, None, mv_w, vec![0]).unwrap();

    // FrexpStruct (#52) vec3 -> OpStore into struct var + AccessChain load
    let fv = b.ext_inst(frexp_v3_ty, None, glsl, 52, vec![Operand::IdRef(c_v)]).unwrap();
    b.store(var_frexp_v3, fv, None, vec![]).unwrap();
    let fv_p1 = b.access_chain(ptr_fn_ivec3, None, var_frexp_v3, vec![c1_i]).unwrap();
    let fv_e = b.load(ivec3, None, fv_p1, None, vec![]).unwrap();
    let fv_e1 = b.composite_extract(i32_ty, None, fv_e, vec![1]).unwrap();

    let exp_sum = b.i_add(i32_ty, None, exp_s, fv_e1).unwrap();
    let exp_f = b.bitcast(f32_ty, None, exp_sum).unwrap();
    let t0 = b.f_add(f32_ty, None, mf, fx).unwrap();
    let t1 = b.f_add(f32_ty, None, whole_s, ms0).unwrap();
    let t2 = b.f_add(f32_ty, None, mv_w0, exp_f).unwrap();
    let t3 = b.f_add(f32_ty, None, t0, t1).unwrap();
    let sum = b.f_add(f32_ty, None, t2, t3).unwrap();
    let p_out = b.access_chain(ptr_ssbo_f32, None, ssbo, vec![c0_i, c0_u]).unwrap();
    b.store(p_out, sum, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![]);
    b.execution_mode(main, ExecutionMode::LocalSize, vec![1, 1, 1]);

    let opts = Options { native_subgroups: true, ..Options::default() };
    let spv = assemble_bytes(b);
    let m = translate_with_options(&spv, &opts).expect("modf/frexp translate");
    let insts = &m.functions[0].blocks[&atrium_spv_ir::BlockId(0)].insts;
    assert!(insts.iter().any(|i| matches!(i.op, Op::FTrunc(_))));
    assert!(insts.iter().any(|i| matches!(i.op, Op::Clz(_))));
    // Confirm vec3 struct member 1 (at 12 -> aligned 16) receives offset 16 store.
    assert!(insts.iter().any(|i| matches!(i.op, Op::AccessChain { byte_offset: 16, .. })));
}
