//! Frontend tests for Int64 + Int64Atomics, Float16 + StorageBuffer16BitAccess,
//! and MSAA OpImageFetch (Dim2D, MS = 1, ImageOperands::SAMPLE).

use atrium_spv_frontend::{translate, FrontendError};
use atrium_spv_ir::{FloatKind, ImageDimensionality, IntKind, Op, Type};
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, ImageOperands, MemoryModel, MemorySemantics, Scope, StorageClass,
};

fn assemble_bytes(b: rspirv::dr::Builder) -> Vec<u8> {
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}

#[test]
fn frontend_int64_ops_atomics_push_and_runtime_array() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Int64);
    b.capability(Capability::Int64Atomics);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let u64_ty = b.type_int(64, 0);
    let i64_ty = b.type_int(64, 1);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let rarr_u64 = b.type_runtime_array(u64_ty);
    b.decorate(rarr_u64, Decoration::ArrayStride, vec![Operand::LiteralBit32(8)]);

    let ssbo_struct = b.type_struct(vec![u64_ty, rarr_u64]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    b.member_decorate(ssbo_struct, 1, Decoration::Offset, vec![Operand::LiteralBit32(8)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_ssbo_u64 = b.type_pointer(None, StorageClass::StorageBuffer, u64_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let pc_struct = b.type_struct(vec![u64_ty]);
    b.decorate(pc_struct, Decoration::Block, vec![]);
    b.member_decorate(pc_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_pc = b.type_pointer(None, StorageClass::PushConstant, pc_struct);
    let ptr_pc_u64 = b.type_pointer(None, StorageClass::PushConstant, u64_ty);
    let pc = b.variable(ptr_pc, None, StorageClass::PushConstant, None);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0_u32 = b.constant_bit32(u32_ty, 0);
    let c1_u32 = b.constant_bit32(u32_ty, 1);
    let c3_u32 = b.constant_bit32(u32_ty, 3);
    let c_u64 = b.constant_bit64(u64_ty, 0x0000_0001_0000_0005);
    let c_i64 = b.constant_bit64(i64_ty, (-7i64) as u64);
    let c_scope = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_sem = b.constant_bit32(u32_ty, MemorySemantics::empty().bits());

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let gx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let gx64 = b.u_convert(u64_ty, None, gx).unwrap();
    let gx_s = b.bitcast(i32_ty, None, gx).unwrap();
    let gx_i64 = b.s_convert(i64_ty, None, gx_s).unwrap();
    let _back32 = b.u_convert(u32_ty, None, gx64).unwrap();

    let pc_ptr = b.access_chain(ptr_pc_u64, None, pc, vec![c0_u32]).unwrap();
    let pc_val = b.load(u64_ty, None, pc_ptr, None, vec![]).unwrap();

    let elem_ptr = b.access_chain(ptr_ssbo_u64, None, ssbo, vec![c1_u32, gx]).unwrap();
    let cur = b.load(u64_ty, None, elem_ptr, None, vec![]).unwrap();

    let add = b.i_add(u64_ty, None, cur, pc_val).unwrap();
    let sub = b.i_sub(u64_ty, None, add, c_u64).unwrap();
    let band = b.bitwise_and(u64_ty, None, sub, gx64).unwrap();
    let bor = b.bitwise_or(u64_ty, None, band, cur).unwrap();
    let bxor = b.bitwise_xor(u64_ty, None, bor, pc_val).unwrap();
    let shl = b.shift_left_logical(u64_ty, None, bxor, c3_u32).unwrap();
    let lshr = b.shift_right_logical(u64_ty, None, shl, c1_u32).unwrap();

    let lshr_i = b.bitcast(i64_ty, None, lshr).unwrap();
    let ashr = b.shift_right_arithmetic(i64_ty, None, gx_i64, c1_u32).unwrap();

    let _eq = b.i_equal(bool_ty, None, lshr, cur).unwrap();
    let _ne = b.i_not_equal(bool_ty, None, lshr, cur).unwrap();
    let ult = b.u_less_than(bool_ty, None, lshr, cur).unwrap();
    let _ugt = b.u_greater_than(bool_ty, None, lshr, cur).unwrap();
    let _ule = b.u_less_than_equal(bool_ty, None, lshr, cur).unwrap();
    let _uge = b.u_greater_than_equal(bool_ty, None, lshr, cur).unwrap();
    let _slt = b.s_less_than(bool_ty, None, ashr, c_i64).unwrap();
    let _sgt = b.s_greater_than(bool_ty, None, lshr_i, c_i64).unwrap();
    let _sle = b.s_less_than_equal(bool_ty, None, ashr, c_i64).unwrap();
    let _sge = b.s_greater_than_equal(bool_ty, None, ashr, c_i64).unwrap();

    let sel = b.select(u64_ty, None, ult, lshr, cur).unwrap();
    b.store(elem_ptr, sel, None, vec![]).unwrap();

    let hdr_ptr = b.access_chain(ptr_ssbo_u64, None, ssbo, vec![c0_u32]).unwrap();
    let _a0 = b.atomic_i_add(u64_ty, None, hdr_ptr, c_scope, c_sem, sel).unwrap();
    let _a1 = b.atomic_u_min(u64_ty, None, hdr_ptr, c_scope, c_sem, sel).unwrap();
    let _a2 = b.atomic_u_max(u64_ty, None, hdr_ptr, c_scope, c_sem, sel).unwrap();
    let _a3 = b.atomic_exchange(u64_ty, None, hdr_ptr, c_scope, c_sem, sel).unwrap();
    let _a4 = b.atomic_compare_exchange(u64_ty, None, hdr_ptr, c_scope, c_sem, c_sem, sel, c_u64).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![gid_var, ssbo, pc]);
    b.execution_mode(main, ExecutionMode::LocalSize, [4u32, 1, 1]);

    let module = translate(&assemble_bytes(b)).expect("Int64 SPIR-V should translate");
    let insts = &module.functions[0].blocks[&module.functions[0].entry_block].insts;

    assert!(insts.iter().any(|i| matches!(i.op, Op::ConstInt { value: 0x0000_0001_0000_0005, kind: IntKind::U64 })));
    assert!(insts.iter().any(|i| matches!(i.op, Op::UConvert(_, IntKind::U64))));
    assert!(insts.iter().any(|i| matches!(i.op, Op::SConvert(_, IntKind::I64))));
    assert!(insts.iter().any(|i| matches!(i.op, Op::UConvert(_, IntKind::U32))));
    assert!(insts.iter().any(|i| matches!(i.op, Op::AtomicIAdd { .. })));
    assert!(insts.iter().any(|i| matches!(i.op, Op::AtomicUMin { .. })));
    assert!(insts.iter().any(|i| matches!(i.op, Op::AtomicUMax { .. })));
    assert!(insts.iter().any(|i| matches!(i.op, Op::AtomicExchange { .. })));
    assert!(insts.iter().any(|i| matches!(i.op, Op::AtomicCompareExchange { .. })));
}

#[test]
fn frontend_float16_storage_buffer_and_fconvert() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Float16);
    b.capability(Capability::StorageBuffer16BitAccess);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let f16_ty = b.type_float(16, None);
    let f32_ty = b.type_float(32, None);
    let void_fn = b.type_function(void, vec![]);

    let rarr_f16 = b.type_runtime_array(f16_ty);
    b.decorate(rarr_f16, Decoration::ArrayStride, vec![Operand::LiteralBit32(2)]);
    let ssbo_struct = b.type_struct(vec![rarr_f16]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_f16 = b.type_pointer(None, StorageClass::StorageBuffer, f16_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c_one_f16 = b.constant_bit32(f16_ty, 0x3C00); // 1.0_f16

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let p0 = b.access_chain(ptr_f16, None, ssbo, vec![c0, c0]).unwrap();
    let p1 = b.access_chain(ptr_f16, None, ssbo, vec![c0, c1]).unwrap();
    let v0_h = b.load(f16_ty, None, p0, None, vec![]).unwrap();
    let v0_f = b.f_convert(f32_ty, None, v0_h).unwrap();
    let c1_f = b.f_convert(f32_ty, None, c_one_f16).unwrap();
    let sum_f = b.f_add(f32_ty, None, v0_f, c1_f).unwrap();
    let sum_h = b.f_convert(f16_ty, None, sum_f).unwrap();
    b.store(p1, sum_h, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let module = translate(&assemble_bytes(b)).expect("Float16 SPIR-V should translate");
    let insts = &module.functions[0].blocks[&module.functions[0].entry_block].insts;

    assert!(insts.iter().any(|i| matches!(i.op, Op::ConstFloat { value, kind: FloatKind::F16 } if (value - 1.0).abs() < 1e-6)));
    assert!(insts.iter().any(|i| matches!(i.op, Op::FConvert(_, FloatKind::F32))));
    assert!(insts.iter().any(|i| matches!(i.op, Op::FConvert(_, FloatKind::F16))));
    assert!(insts.iter().any(|i| i.result.as_ref().is_some_and(|v| v.ty == Type::F16)));
}

#[test]
fn frontend_msaa_image_fetch_sample() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_ty = b.type_int(32, 1);
    let u32_ty = b.type_int(32, 0);
    let f32_ty = b.type_float(32, None);
    let ivec2 = b.type_vector(i32_ty, 2);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let msaa_img_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 1, 1, ImageFormat::Unknown, None);
    let ptr_img = b.type_pointer(None, StorageClass::UniformConstant, msaa_img_ty);
    let img_var = b.variable(ptr_img, None, StorageClass::UniformConstant, None);
    b.decorate(img_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(img_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let ssbo_struct = b.type_struct(vec![vec4]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_vec4 = b.type_pointer(None, StorageClass::StorageBuffer, vec4);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let c0_u = b.constant_bit32(u32_ty, 0);
    let c3_i = b.constant_bit32(i32_ty, 3);
    let c5_i = b.constant_bit32(i32_ty, 5);
    let c2_s = b.constant_bit32(i32_ty, 2);
    let coord = b.constant_composite(ivec2, vec![c3_i, c5_i]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let img = b.load(msaa_img_ty, None, img_var, None, vec![]).unwrap();
    let tex = b
        .image_fetch(
            vec4,
            None,
            img,
            coord,
            Some(ImageOperands::SAMPLE),
            vec![Operand::IdRef(c2_s)],
        )
        .unwrap();
    let dst = b.access_chain(ptr_vec4, None, ssbo, vec![c0_u]).unwrap();
    b.store(dst, tex, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![img_var, ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let module = translate(&assemble_bytes(b)).expect("MSAA ImageFetch should translate");
    let insts = &module.functions[0].blocks[&module.functions[0].entry_block].insts;

    let fetch = insts
        .iter()
        .find(|i| matches!(i.op, Op::ImageFetch { .. }))
        .expect("expected Op::ImageFetch");
    match &fetch.op {
        Op::ImageFetch { image, lod, sample, .. } => {
            assert_eq!(image.ty, Type::Image(ImageDimensionality::Dim2DMS));
            assert!(lod.is_none());
            assert!(sample.is_some());
        }
        _ => unreachable!(),
    }
}

#[test]
fn frontend_rejects_msaa_image_fetch_without_sample() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let ivec2 = b.type_vector(i32_ty, 2);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let msaa_img_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 1, 1, ImageFormat::Unknown, None);
    let ptr_img = b.type_pointer(None, StorageClass::UniformConstant, msaa_img_ty);
    let img_var = b.variable(ptr_img, None, StorageClass::UniformConstant, None);
    b.decorate(img_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(img_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let c0_i = b.constant_bit32(i32_ty, 0);
    let coord = b.constant_composite(ivec2, vec![c0_i, c0_i]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let img = b.load(msaa_img_ty, None, img_var, None, vec![]).unwrap();
    let _tex = b.image_fetch(vec4, None, img, coord, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![img_var]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let err = translate(&assemble_bytes(b)).expect_err("Dim2DMS ImageFetch without SAMPLE must fail");
    assert!(matches!(err, FrontendError::Malformed(_)), "unexpected error: {err:?}");
}

#[test]
fn frontend_int64_atomic_isub_increment_decrement() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Int64);
    b.capability(Capability::Int64Atomics);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let u64_ty = b.type_int(64, 0);
    let i64_ty = b.type_int(64, 1);
    let void_fn = b.type_function(void, vec![]);

    let ssbo_struct = b.type_struct(vec![u64_ty, i64_ty]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    b.member_decorate(ssbo_struct, 1, Decoration::Offset, vec![Operand::LiteralBit32(8)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_u64 = b.type_pointer(None, StorageClass::StorageBuffer, u64_ty);
    let ptr_i64 = b.type_pointer(None, StorageClass::StorageBuffer, i64_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let c0_u32 = b.constant_bit32(u32_ty, 0);
    let c1_u32 = b.constant_bit32(u32_ty, 1);
    let c5_u64 = b.constant_bit64(u64_ty, 5);
    let c7_i64 = b.constant_bit64(i64_ty, 7);
    let c_scope = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_sem = b.constant_bit32(u32_ty, MemorySemantics::empty().bits());

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let p_u64 = b.access_chain(ptr_u64, None, ssbo, vec![c0_u32]).unwrap();
    let p_i64 = b.access_chain(ptr_i64, None, ssbo, vec![c1_u32]).unwrap();
    let _inc = b.atomic_i_increment(u64_ty, None, p_u64, c_scope, c_sem).unwrap();
    let _dec = b.atomic_i_decrement(u64_ty, None, p_u64, c_scope, c_sem).unwrap();
    let _sub_u = b.atomic_i_sub(u64_ty, None, p_u64, c_scope, c_sem, c5_u64).unwrap();
    let _sub_i = b.atomic_i_sub(i64_ty, None, p_i64, c_scope, c_sem, c7_i64).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let module = translate(&assemble_bytes(b)).expect("64-bit AtomicISub/Inc/Dec should translate");
    let insts = &module.functions[0].blocks[&module.functions[0].entry_block].insts;

    assert!(insts.iter().any(|i| matches!(i.op, Op::ConstInt { value: 1, kind: IntKind::U64 })
        && i.result.as_ref().is_some_and(|v| v.ty == Type::U64)));
    assert!(insts.iter().any(|i| matches!(i.op, Op::ConstInt { value: -1, kind: IntKind::U64 })
        && i.result.as_ref().is_some_and(|v| v.ty == Type::U64)));
    assert!(insts.iter().any(|i| matches!(i.op, Op::ConstInt { value: 0, kind: IntKind::U64 })
        && i.result.as_ref().is_some_and(|v| v.ty == Type::U64)));
    assert!(insts.iter().any(|i| matches!(i.op, Op::ConstInt { value: 0, kind: IntKind::I64 })
        && i.result.as_ref().is_some_and(|v| v.ty == Type::I64)));
    assert!(!insts.iter().any(|i| matches!(i.op, Op::ConstInt { kind: IntKind::U32 | IntKind::I32, .. })
        && i.result.as_ref().is_some_and(|v| matches!(v.ty, Type::I64 | Type::U64))));
    assert!(insts.iter().any(|i| matches!(i.op, Op::ISub(..))
        && i.result.as_ref().is_some_and(|v| v.ty == Type::I64)));
    assert!(insts.iter().any(|i| matches!(i.op, Op::AtomicIAdd { .. })
        && i.result.as_ref().is_some_and(|v| v.ty == Type::I64)));
}
