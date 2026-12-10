use atrium_spv_frontend::{translate, FrontendError};
use atrium_spv_ir::Op;
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Function, Instruction, Module, Operand};
use rspirv::spirv::{
    AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
    MemoryModel, Op as SpvOp, StorageClass, Word,
};

fn assemble_bytes(m: &Module) -> Vec<u8> {
    m.assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

#[test]
fn malformed_ray_query_operand_returns_err_instead_of_panic() {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::RayQueryKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_t = b.type_function(void, []);
    let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, f, "main", &[] as &[Word]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let mut m = b.module();
    let bogus_rq: Word = 9999;
    m.functions[0].blocks[0].instructions.insert(
        0,
        Instruction::new(SpvOp::RayQueryTerminateKHR, None, None, vec![Operand::IdRef(bogus_rq)]),
    );
    let bytes = assemble_bytes(&m);
    let err = translate(&bytes).expect_err("undefined RayQuery operand must return Err");
    assert!(matches!(err, FrontendError::Malformed(_)), "got {err:?}");
}

#[test]
fn cyclic_struct_in_function_scratch_returns_err() {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_t = b.type_function(void, []);
    let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, f, "main", &[] as &[Word]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let mut m = b.module();
    let struct_id: Word = 100;
    let ptr_id: Word = 101;
    let var_id: Word = 102;
    m.types_global_values.push(Instruction::new(
        SpvOp::TypeStruct,
        None,
        Some(struct_id),
        vec![Operand::IdRef(struct_id)],
    ));
    m.types_global_values.push(Instruction::new(
        SpvOp::TypePointer,
        None,
        Some(ptr_id),
        vec![
            Operand::StorageClass(StorageClass::Function),
            Operand::IdRef(struct_id),
        ],
    ));
    m.functions[0].blocks[0].instructions.insert(
        0,
        Instruction::new(
            SpvOp::Variable,
            Some(ptr_id),
            Some(var_id),
            vec![Operand::StorageClass(StorageClass::Function)],
        ),
    );
    m.header.as_mut().unwrap().bound = 110;
    let bytes = assemble_bytes(&m);
    assert!(translate(&bytes).is_err());
}

#[test]
fn cyclic_struct_in_workgroup_returns_err() {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_t = b.type_function(void, []);
    let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    let wg_var: Word = 102;
    b.entry_point(ExecutionModel::GLCompute, f, "main", [wg_var]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let mut m = b.module();
    let struct_id: Word = 100;
    let ptr_id: Word = 101;
    m.types_global_values.push(Instruction::new(
        SpvOp::TypeStruct,
        None,
        Some(struct_id),
        vec![Operand::IdRef(struct_id)],
    ));
    m.types_global_values.push(Instruction::new(
        SpvOp::TypePointer,
        None,
        Some(ptr_id),
        vec![
            Operand::StorageClass(StorageClass::Workgroup),
            Operand::IdRef(struct_id),
        ],
    ));
    m.types_global_values.push(Instruction::new(
        SpvOp::Variable,
        Some(ptr_id),
        Some(wg_var),
        vec![Operand::StorageClass(StorageClass::Workgroup)],
    ));
    m.header.as_mut().unwrap().bound = 110;
    let bytes = assemble_bytes(&m);
    assert!(translate(&bytes).is_err());
}

#[test]
fn huge_function_scratch_array_does_not_wrap_below_4096() {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    // 0x4000_0000 * 4 = 0x1_0000_0000 (overflows u32 -> 0 in unchecked math).
    // Also test 0x3fff_fffd * 4 = 0xffff_fff4, which + 15 wraps below 4096 in unchecked math!
    let len_id = b.constant_bit32(u32_t, 0x3fff_fffd);
    let arr_t = b.type_array(u32_t, len_id);
    let ptr_arr = b.type_pointer(None, StorageClass::Function, arr_t);
    let fn_t = b.type_function(void, []);
    let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let _v = b.variable(ptr_arr, None, StorageClass::Function, None);
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, f, "main", &[] as &[Word]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let bytes = assemble_bytes(&b.module());
    let err = translate(&bytes).expect_err("huge scratch array must be rejected");
    assert!(matches!(err, FrontendError::Unsupported(_)), "got {err:?}");
}

#[test]
fn exponential_call_dag_is_rejected_by_inline_budget() {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_t = b.type_function(void, []);

    // Build a 16-level DAG where f_i calls f_{i-1} 4 times -> 4^15 = 10^9 calls if unbounded.
    let mut fns = Vec::new();
    let f0 = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    fns.push(f0);

    for _ in 1..=15 {
        let prev = *fns.last().unwrap();
        let fi = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        for _ in 0..4 {
            b.function_call(void, None, prev, []).unwrap();
        }
        b.ret().unwrap();
        b.end_function().unwrap();
        fns.push(fi);
    }

    let entry = *fns.last().unwrap();
    b.entry_point(ExecutionModel::GLCompute, entry, "main", &[] as &[Word]);
    b.execution_mode(entry, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let bytes = assemble_bytes(&b.module());
    let err = translate(&bytes).expect_err("exponential call DAG must hit inline budget");
    assert!(matches!(err, FrontendError::Unsupported(_)), "got {err:?}");
}

#[test]
fn inline_empty_callee_block_returns_malformed_instead_of_panic() {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_t = b.type_function(void, []);

    let callee = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.end_function().unwrap();

    let main = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.function_call(void, None, callee, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", &[] as &[Word]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let mut m = b.module();
    let err = atrium_spv_frontend::inline::inline_calls(&mut m)
        .expect_err("empty-block callee must return Err(Malformed)");
    assert!(matches!(err, FrontendError::Malformed(_)), "got {err:?}");
}

#[test]
fn workgroup_vec3_aligns_to_16() {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let vec3_t = b.type_vector(f32_t, 3);
    let ptr_vec3 = b.type_pointer(None, StorageClass::Workgroup, vec3_t);
    let wg0 = b.variable(ptr_vec3, None, StorageClass::Workgroup, None);
    let wg1 = b.variable(ptr_vec3, None, StorageClass::Workgroup, None);

    let fn_t = b.type_function(void, []);
    let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let _l0 = b.load(vec3_t, None, wg0, None, []).unwrap();
    let _l1 = b.load(vec3_t, None, wg1, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, f, "main", [wg0, wg1]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let ir = translate(&assemble_bytes(&b.module())).unwrap();
    // First vec3 at 0..12, second vec3 aligned to 16 (not 12!) -> 16..28 total.
    let mut offs: Vec<u32> = ir.functions[0].workgroup_var_offset.values().copied().collect();
    offs.sort_unstable();
    assert_eq!(offs, vec![0, 16]);
    assert_eq!(ir.functions[0].workgroup_size, 28);
}

#[test]
fn access_chain_local_struct_vec3_aligns_to_16() {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let vec3_t = b.type_vector(f32_t, 3);
    let st_t = b.type_struct([u32_t, vec3_t]);
    let ptr_st = b.type_pointer(None, StorageClass::Function, st_t);
    let ptr_vec3 = b.type_pointer(None, StorageClass::Function, vec3_t);
    let c1 = b.constant_bit32(u32_t, 1);

    let fn_t = b.type_function(void, []);
    let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let var = b.variable(ptr_st, None, StorageClass::Function, None);
    let _p = b.access_chain(ptr_vec3, None, var, [c1]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, f, "main", &[] as &[Word]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let ir = translate(&assemble_bytes(&b.module())).unwrap();
    let ptr_off = ir.functions[0]
        .blocks
        .values()
        .flat_map(|blk| blk.insts.iter())
        .find_map(|i| match i.op {
            Op::AccessChain { byte_offset, .. } => Some(byte_offset),
            _ => None,
        })
        .expect("PtrOffset must be emitted");
    assert_eq!(ptr_off, 16, "vec3 struct member after u32 must align to 16");
}

#[test]
fn empty_block_function_returns_malformed() {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_t = b.type_function(void, []);
    let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, f, "main", &[] as &[Word]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);
    let m = b.module();
    let _ = Function::default();
    let _ = Decoration::Binding;
    let err = translate(&assemble_bytes(&m)).expect_err("empty function must return Err");
    assert!(matches!(err, FrontendError::Malformed(_)), "got {err:?}");
}

#[test]
fn arrayed_non_2d_image_and_malformed_arrayed_operand_fail_closed() {
    use atrium_spv_ir::{ImageDimensionality, Type};
    use rspirv::spirv::{Dim, ImageFormat};

    let build_with_image = |dim: Dim, arrayed_op: Operand| {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let f32_t = b.type_float(32, None);
        let fn_t = b.type_function(void, []);
        let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, f, "main", &[] as &[Word]);
        b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

        let mut m = b.module();
        let img_id = m.types_global_values.len() as Word + 100;
        m.types_global_values.push(Instruction::new(
            SpvOp::TypeImage,
            None,
            Some(img_id),
            vec![
                Operand::IdRef(f32_t),
                Operand::Dim(dim),
                Operand::LiteralBit32(0),
                arrayed_op,
                Operand::LiteralBit32(0),
                Operand::LiteralBit32(1),
                Operand::ImageFormat(ImageFormat::Unknown),
            ],
        ));
        m
    };

    // Dim3D + Arrayed=1 must fail closed with Unsupported (no 3D arrays in SPIR-V/Vulkan).
    let d3_arr = build_with_image(Dim::Dim3D, Operand::LiteralBit32(1));
    assert!(matches!(
        translate(&assemble_bytes(&d3_arr)),
        Err(FrontendError::Unsupported(_))
    ));

    // DimCube + Arrayed=1 and Dim1D + Arrayed=1 are supported in Wave 43.
    let cube_arr = build_with_image(Dim::DimCube, Operand::LiteralBit32(1));
    assert!(translate(&assemble_bytes(&cube_arr)).is_ok());
    let d1_arr = build_with_image(Dim::Dim1D, Operand::LiteralBit32(1));
    assert!(translate(&assemble_bytes(&d1_arr)).is_ok());

    // Dim2D + Arrayed=1 remains supported as Dim2DArray.
    let mut d2_arr_b = Builder::new();
    d2_arr_b.capability(Capability::Shader);
    d2_arr_b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = d2_arr_b.type_void();
    let f32_t = d2_arr_b.type_float(32, None);
    let img_2d_arr = d2_arr_b.type_image(f32_t, Dim::Dim2D, 0, 1, 0, 1, ImageFormat::Unknown, None);
    let ptr_t = d2_arr_b.type_pointer(None, StorageClass::UniformConstant, img_2d_arr);
    let var = d2_arr_b.variable(ptr_t, None, StorageClass::UniformConstant, None);
    d2_arr_b.decorate(var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    d2_arr_b.decorate(var, Decoration::Binding, [Operand::LiteralBit32(0)]);
    let fn_t = d2_arr_b.type_function(void, []);
    let f = d2_arr_b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    d2_arr_b.begin_block(None).unwrap();
    let _ = d2_arr_b.load(img_2d_arr, None, var, None, []).unwrap();
    d2_arr_b.ret().unwrap();
    d2_arr_b.end_function().unwrap();
    d2_arr_b.entry_point(ExecutionModel::GLCompute, f, "main", [var]);
    d2_arr_b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);
    let ir = translate(&assemble_bytes(&d2_arr_b.module())).unwrap();
    assert!(ir.functions[0]
        .blocks
        .values()
        .flat_map(|blk| blk.insts.iter())
        .any(|i| matches!(i.result.as_ref().map(|v| &v.ty), Some(Type::Image(ImageDimensionality::Dim2DArray)))));
}

#[test]
fn workgroup_array_respects_array_stride() {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::Int8);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let u8_t = b.type_int(8, 0);
    let u32_t = b.type_int(32, 0);
    let len4 = b.constant_bit32(u32_t, 4);
    let arr_t = b.type_array(u8_t, len4);
    b.decorate(arr_t, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let ptr_arr = b.type_pointer(None, StorageClass::Workgroup, arr_t);
    let wg0 = b.variable(ptr_arr, None, StorageClass::Workgroup, None);
    let wg1 = b.variable(ptr_arr, None, StorageClass::Workgroup, None);

    let ptr_u8 = b.type_pointer(None, StorageClass::Workgroup, u8_t);
    let c0 = b.constant_bit32(u32_t, 0);
    let fn_t = b.type_function(void, []);
    let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let elem0 = b.access_chain(ptr_u8, None, wg0, [c0]).unwrap();
    let elem1 = b.access_chain(ptr_u8, None, wg1, [c0]).unwrap();
    let _l0 = b.load(u8_t, None, elem0, None, []).unwrap();
    let _l1 = b.load(u8_t, None, elem1, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, f, "main", [wg0, wg1]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let ir = translate(&assemble_bytes(&b.module())).unwrap();
    let mut offs: Vec<u32> = ir.functions[0].workgroup_var_offset.values().copied().collect();
    offs.sort_unstable();
    // Each u8[4] with ArrayStride=4 occupies 16 bytes -> offsets [0, 16], total 32 bytes.
    assert_eq!(offs, vec![0, 16]);
    assert_eq!(ir.functions[0].workgroup_size, 32);
}

#[test]
fn bitcast_with_bool_rejected() {
    for i_to_bool in [true, false] {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let bool_t = b.type_bool();
        let i32_t = b.type_int(32, 1);
        let c_true = b.constant_true(bool_t);
        let c_1 = b.constant_bit32(i32_t, 1);
        let fn_t = b.type_function(void, []);
        let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        if i_to_bool {
            let _ = b.bitcast(bool_t, None, c_1).unwrap();
        } else {
            let _ = b.bitcast(i32_t, None, c_true).unwrap();
        }
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, f, "main", []);
        b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

        let err = translate(&assemble_bytes(&b.module()))
            .expect_err("OpBitcast with Bool must be rejected");
        assert!(matches!(err, FrontendError::Unsupported(_)), "got {err:?}");
    }
}

#[test]
fn wave43_1d_array_cube_array_helper_scratch_bitfield_and_f16_exp2() {
    use rspirv::spirv::{BuiltIn, Dim, ImageFormat};

    // 1. Sampled1D + Image1D + SampledCubeArray + ImageCubeArray + F16 Exp2 + HelperInvocation (Frag).
    let mut b = Builder::new();
    b.set_version(1, 3);
    let glsl_ext = b.ext_inst_import("GLSL.std.450");
    b.capability(Capability::Shader);
    b.capability(Capability::Float16);
    b.capability(Capability::Sampled1D);
    b.capability(Capability::Image1D);
    b.capability(Capability::SampledCubeArray);
    b.capability(Capability::ImageCubeArray);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f16_t = b.type_float(16, None);
    let f32_t = b.type_float(32, None);
    let bool_t = b.type_bool();
    let f16v2 = b.type_vector(f16_t, 2);
    let f32v4 = b.type_vector(f32_t, 4);
    let img1d_arr = b.type_image(f32_t, Dim::Dim1D, 0, 1, 0, 1, ImageFormat::Unknown, None);
    let imgcube_arr = b.type_image(f32_t, Dim::DimCube, 0, 1, 0, 1, ImageFormat::Unknown, None);
    let p_in_bool = b.type_pointer(None, StorageClass::Input, bool_t);
    let p_out_v4 = b.type_pointer(None, StorageClass::Output, f32v4);
    let p_img1d = b.type_pointer(None, StorageClass::UniformConstant, img1d_arr);
    let p_imgca = b.type_pointer(None, StorageClass::UniformConstant, imgcube_arr);

    let helper_var = b.variable(p_in_bool, None, StorageClass::Input, None);
    b.decorate(helper_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::HelperInvocation)]);
    let out_var = b.variable(p_out_v4, None, StorageClass::Output, None);
    b.decorate(out_var, Decoration::Location, [Operand::LiteralBit32(0)]);
    let v1d = b.variable(p_img1d, None, StorageClass::UniformConstant, None);
    b.decorate(v1d, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v1d, Decoration::Binding, [Operand::LiteralBit32(0)]);
    let vca = b.variable(p_imgca, None, StorageClass::UniformConstant, None);
    b.decorate(vca, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(vca, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let c1_f16 = b.constant_bit32(f16_t, 0x3c00);
    let cv_f16 = b.constant_composite(f16v2, [c1_f16, c1_f16]);
    let c0_f32 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let _is_h = b.load(bool_t, None, helper_var, None, []).unwrap();
    let e2 = b.ext_inst(f16v2, None, glsl_ext, 28, [Operand::IdRef(cv_f16)]).unwrap();
    let e0 = b.composite_extract(f16_t, None, e2, [0]).unwrap();
    let e0_32 = b.f_convert(f32_t, None, e0).unwrap();
    let out_v = b.composite_construct(f32v4, None, [e0_32, c0_f32, c0_f32, c0_f32]).unwrap();
    b.store(out_var, out_v, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, f, "main", [helper_var, out_var]);
    b.execution_mode(f, ExecutionMode::OriginUpperLeft, []);

    let ir = translate(&assemble_bytes(&b.module()))
        .expect("1DArray + CubeArray + HelperInvocation + F16 Exp2 must translate");
    assert!(ir.uniforms.iter().any(|u| matches!(
        u.ty,
        atrium_spv_ir::Type::Image(atrium_spv_ir::ImageDimensionality::Dim1DArray)
    )));
    assert!(ir.uniforms.iter().any(|u| matches!(
        u.ty,
        atrium_spv_ir::Type::Image(atrium_spv_ir::ImageDimensionality::CubeArray)
    )));

    // 2. Compute with BitFieldSExtract (i64 offset/count) + 8192-byte function scratch array.
    let mut b2 = Builder::new();
    b2.capability(Capability::Shader);
    b2.capability(Capability::Int64);
    b2.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void2 = b2.type_void();
    let i32_t2 = b2.type_int(32, 1);
    let i64_t2 = b2.type_int(64, 1);
    let i32v4 = b2.type_vector(i32_t2, 4);
    let u32_t2 = b2.type_int(32, 0);
    let c2048 = b2.constant_bit32(u32_t2, 2048); // 8192 bytes > 4096
    let arr_t = b2.type_array(u32_t2, c2048);
    let ptr_fn_arr = b2.type_pointer(None, StorageClass::Function, arr_t);
    let c0_32 = b2.constant_bit32(i32_t2, 0x1234_5678u32);
    let cv4 = b2.constant_composite(i32v4, [c0_32, c0_32, c0_32, c0_32]);
    let off64 = b2.constant_bit64(i64_t2, 4);
    let cnt64 = b2.constant_bit64(i64_t2, 8);
    let fn_t2 = b2.type_function(void2, []);
    let f2 = b2.begin_function(void2, None, FunctionControl::NONE, fn_t2).unwrap();
    b2.begin_block(None).unwrap();
    let _scratch = b2.variable(ptr_fn_arr, None, StorageClass::Function, None);
    let _ext = b2.bit_field_s_extract(i32v4, None, cv4, off64, cnt64).unwrap();
    b2.ret().unwrap();
    b2.end_function().unwrap();
    b2.entry_point(ExecutionModel::GLCompute, f2, "main", &[] as &[Word]);
    b2.execution_mode(f2, ExecutionMode::LocalSize, [1u32, 1, 1]);

    translate(&assemble_bytes(&b2.module()))
        .expect("i64 BitFieldSExtract + 8192-byte scratch must translate");

    // 3. OpImageSampleExplicitLod with ImageOperands::GRAD translates and rejects missing grad args.
    let mut b3 = Builder::new();
    b3.capability(Capability::Shader);
    b3.capability(Capability::SampledCubeArray);
    b3.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void3 = b3.type_void();
    let f32_t3 = b3.type_float(32, None);
    let f32v3 = b3.type_vector(f32_t3, 3);
    let f32v4 = b3.type_vector(f32_t3, 4);
    let img_ca = b3.type_image(f32_t3, Dim::DimCube, 0, 1, 0, 1, ImageFormat::Unknown, None);
    let si_ca = b3.type_sampled_image(img_ca);
    let p_si = b3.type_pointer(None, StorageClass::UniformConstant, si_ca);
    let si_var = b3.variable(p_si, None, StorageClass::UniformConstant, None);
    b3.decorate(si_var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b3.decorate(si_var, Decoration::Binding, [Operand::LiteralBit32(0)]);
    let c0_f32_3 = b3.constant_bit32(f32_t3, 0.5f32.to_bits());
    let grad = b3.constant_composite(f32v3, [c0_f32_3, c0_f32_3, c0_f32_3]);
    let coord4 = b3.constant_composite(f32v4, [c0_f32_3, c0_f32_3, c0_f32_3, c0_f32_3]);
    let fn_t3 = b3.type_function(void3, []);
    let f3 = b3.begin_function(void3, None, FunctionControl::NONE, fn_t3).unwrap();
    b3.begin_block(None).unwrap();
    let si_loaded = b3.load(si_ca, None, si_var, None, []).unwrap();
    let _sampled = b3
        .image_sample_explicit_lod(
            f32v4,
            None,
            si_loaded,
            coord4,
            rspirv::spirv::ImageOperands::GRAD,
            [Operand::IdRef(grad), Operand::IdRef(grad)],
        )
        .unwrap();
    b3.ret().unwrap();
    b3.end_function().unwrap();
    b3.entry_point(ExecutionModel::GLCompute, f3, "main", &[] as &[Word]);
    b3.execution_mode(f3, ExecutionMode::LocalSize, [1u32, 1, 1]);
    let mut m_bad = b3.module();
    translate(&assemble_bytes(&m_bad))
        .expect("OpImageSampleExplicitLod with Grad operands must translate");

    for inst in &mut m_bad.functions[0].blocks[0].instructions {
        if inst.class.opcode == SpvOp::ImageSampleExplicitLod {
            *inst.operands.last_mut().unwrap() = Operand::IdRef(99999);
        }
    }
    let err = translate(&assemble_bytes(&m_bad))
        .expect_err("Grad missing dy definition must return Malformed");
    assert!(matches!(err, FrontendError::Malformed(_)), "got {err:?}");
}

#[test]
fn wave44_subgroup_rotate_float_controls2_reconvergence_and_f32_atomics_translate() {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
        MemoryModel, Scope, StorageClass,
    };

    let assemble_bytes = |m: &rspirv::dr::Module| -> Vec<u8> {
        m.assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
    };

    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::GroupNonUniform);
    b.capability(Capability::GroupNonUniformRotateKHR);
    b.capability(Capability::FloatControls2);
    b.capability(Capability::AtomicFloat32AddEXT);
    b.capability(Capability::AtomicFloat32MinMaxEXT);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void_t = b.type_void();
    let f32_t = b.type_float(32, None);
    let u32_t = b.type_int(32, 0);
    let st_t = b.type_struct([f32_t]);
    b.decorate(st_t, Decoration::Block, []);
    b.member_decorate(st_t, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st_t);
    let ptr_f32 = b.type_pointer(None, StorageClass::StorageBuffer, f32_t);
    let var = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(var, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let fn_t = b.type_function(void_t, []);
    let f = b.begin_function(void_t, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let c0_u = b.constant_bit32(u32_t, 0);
    let c1_u = b.constant_bit32(u32_t, 1);
    let c4_u = b.constant_bit32(u32_t, 4);
    let scope = b.constant_bit32(u32_t, Scope::Subgroup as u32);
    let sem = b.constant_bit32(u32_t, 0);
    let val_f = b.constant_bit32(f32_t, 1.5f32.to_bits());
    b.decorate(val_f, Decoration::FPFastMathMode, [Operand::FPFastMathMode(rspirv::spirv::FPFastMathMode::NSZ)]);

    let rot_full = b
        .group_non_uniform_rotate_khr(f32_t, None, scope, val_f, c1_u, None)
        .unwrap();
    let rot_cl = b
        .group_non_uniform_rotate_khr(f32_t, None, scope, rot_full, c1_u, Some(c4_u))
        .unwrap();
    let elem = b.access_chain(ptr_f32, None, var, [c0_u]).unwrap();
    let a1 = b.atomic_f_add_ext(f32_t, None, elem, scope, sem, rot_cl).unwrap();
    let a2 = b.atomic_f_min_ext(f32_t, None, elem, scope, sem, a1).unwrap();
    let a3 = b.atomic_f_max_ext(f32_t, None, elem, scope, sem, a2).unwrap();
    let _ex = b.atomic_exchange(f32_t, None, elem, scope, sem, a3).unwrap();
    let _ld = b.atomic_load(f32_t, None, elem, scope, sem).unwrap();
    b.atomic_store(elem, scope, sem, a3).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, f, "main", &[] as &[u32]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);
    b.execution_mode(f, ExecutionMode::MaximallyReconvergesKHR, []);

    let bytes = assemble_bytes(&b.module());
    atrium_spv_frontend::translate_with_options(
        &bytes,
        &atrium_spv_frontend::Options {
            native_subgroups: true,
            ..Default::default()
        },
    )
    .expect("Wave 44 rotate + float_controls2 + reconvergence + f32 atomics must translate");
}

#[test]
fn wave45_shader_clock_and_khr_subgroup_vote_ballot_translate() {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, Scope, StorageClass,
    };

    let assemble_bytes = |m: &rspirv::dr::Module| -> Vec<u8> {
        m.assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
    };

    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::Int64);
    b.capability(Capability::ShaderClockKHR);
    b.capability(Capability::SubgroupVoteKHR);
    b.capability(Capability::SubgroupBallotKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void_t = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let u64_t = b.type_int(64, 0);
    let uvec2_t = b.type_vector(u32_t, 2);
    let uvec4_t = b.type_vector(u32_t, 4);

    let st_t = b.type_struct([u64_t]);
    b.decorate(st_t, Decoration::Block, []);
    b.member_decorate(st_t, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st_t);
    let ptr_u64 = b.type_pointer(None, StorageClass::StorageBuffer, u64_t);
    let var = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(var, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let ptr_in_uvec4 = b.type_pointer(None, StorageClass::Input, uvec4_t);
    let eq_var = b.variable(ptr_in_uvec4, None, StorageClass::Input, None);
    b.decorate(eq_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::SubgroupEqMask)]);
    let gt_var = b.variable(ptr_in_uvec4, None, StorageClass::Input, None);
    b.decorate(gt_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::SubgroupGtMask)]);

    let fn_t = b.type_function(void_t, []);
    let f = b.begin_function(void_t, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let c0_u = b.constant_bit32(u32_t, 0);
    let scope_dev = b.constant_bit32(u32_t, Scope::Device as u32);
    let scope_sg = b.constant_bit32(u32_t, Scope::Subgroup as u32);
    let ctrue = b.constant_true(bool_t);

    let clk64 = b.read_clock_khr(u64_t, None, scope_dev).unwrap();
    let _clk2 = b.read_clock_khr(uvec2_t, None, scope_sg).unwrap();
    let _all = b.subgroup_all_khr(bool_t, None, ctrue).unwrap();
    let _any = b.subgroup_any_khr(bool_t, None, ctrue).unwrap();
    let _eq = b.subgroup_all_equal_khr(bool_t, None, c0_u).unwrap();
    let bal = b.subgroup_ballot_khr(uvec4_t, None, ctrue).unwrap();
    let bal_x = b.composite_extract(u32_t, None, bal, [0]).unwrap();
    let _first = b.subgroup_first_invocation_khr(u32_t, None, bal_x).unwrap();
    let _read = b.subgroup_read_invocation_khr(u32_t, None, bal_x, c0_u).unwrap();
    let _eqm = b.load(uvec4_t, None, eq_var, None, []).unwrap();
    let _gtm = b.load(uvec4_t, None, gt_var, None, []).unwrap();

    let elem = b.access_chain(ptr_u64, None, var, [c0_u]).unwrap();
    b.store(elem, clk64, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, f, "main", &[eq_var, gt_var]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let bytes = assemble_bytes(&b.module());
    for native in [false, true] {
        let m = atrium_spv_frontend::translate_with_options(
            &bytes,
            &atrium_spv_frontend::Options {
                native_subgroups: native,
                ..Default::default()
            },
        )
        .expect("Wave 45 clock + KHR vote/ballot must translate");
        let saw_clock = m.functions.iter().flat_map(|func| func.blocks.values()).flat_map(|blk| &blk.insts)
            .any(|i| matches!(i.op, atrium_spv_ir::Op::ReadClock { device_scope: true }));
        assert!(saw_clock, "expected Op::ReadClock(device_scope=true) in translated IR");
    }
}

#[test]
fn wave45_copy_memory_lowers_to_load_and_store() {
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void_t = b.type_void();
    let u32_t = b.type_int(32, 0);
    let st_t = b.type_struct([u32_t, u32_t]);
    b.decorate(st_t, Decoration::Block, []);
    b.member_decorate(st_t, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(st_t, 1, Decoration::Offset, [Operand::LiteralBit32(4)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st_t);
    let ptr_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let ptr_fn_u32 = b.type_pointer(None, StorageClass::Function, u32_t);
    let var = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(var, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let fn_t = b.type_function(void_t, []);
    let f = b.begin_function(void_t, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let tmp = b.variable(ptr_fn_u32, None, StorageClass::Function, None);
    let c0_u = b.constant_bit32(u32_t, 0);
    let c1_u = b.constant_bit32(u32_t, 1);
    let src = b.access_chain(ptr_u32, None, var, [c0_u]).unwrap();
    let dst = b.access_chain(ptr_u32, None, var, [c1_u]).unwrap();
    b.copy_memory(tmp, src, None, None, []).unwrap();
    b.copy_memory(dst, tmp, None, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, f, "main", &[] as &[u32]);
    b.execution_mode(f, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let bytes = assemble_bytes(&b.module());
    let m = atrium_spv_frontend::translate(&bytes).expect("OpCopyMemory must translate");
    let has_store = m.functions.iter().flat_map(|func| func.blocks.values()).flat_map(|blk| &blk.insts)
        .any(|i| matches!(i.op, atrium_spv_ir::Op::Store { .. }));
    assert!(has_store, "expected CopyMemory to lower to Load + Store");
}
