use atrium_spv_frontend::{translate, translate_with_options, Options as SpvOptions};
use atrium_spv_ir::{Op, StorageClass as IrStorageClass, Type};
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, Capability, Decoration, ExecutionModel, FunctionControl, MemoryModel,
    StorageClass,
};

fn build_shader_record_matrix_spv(
    cols: u32,
    rows: u32,
    matrix_stride: u32,
    row_major: bool,
    indexed_access_only: bool,
) -> Vec<u8> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 4);
    b.capability(Capability::RayTracingKHR);
    b.extension("SPV_KHR_ray_tracing");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let u32_t = b.type_int(32, 0);
    let i32_t = b.type_int(32, 1);
    let col_t = b.type_vector(f32_t, rows);
    let mat_t = b.type_matrix(col_t, cols);
    let fn_t = b.type_function(void, []);

    let srb_st = b.type_struct([mat_t]);
    b.decorate(srb_st, Decoration::Block, []);
    b.member_decorate(srb_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(srb_st, 0, Decoration::ColMajor, []);
    if row_major {
        b.member_decorate(srb_st, 0, Decoration::RowMajor, []);
    }
    b.member_decorate(
        srb_st,
        0,
        Decoration::MatrixStride,
        [Operand::LiteralBit32(matrix_stride)],
    );
    let ptr_srb = b.type_pointer(None, StorageClass::ShaderRecordBufferKHR, srb_st);
    let ptr_mat = b.type_pointer(None, StorageClass::ShaderRecordBufferKHR, mat_t);
    let ptr_col = b.type_pointer(None, StorageClass::ShaderRecordBufferKHR, col_t);
    let ptr_f32 = b.type_pointer(None, StorageClass::ShaderRecordBufferKHR, f32_t);
    let v_srb = b.variable(ptr_srb, None, StorageClass::ShaderRecordBufferKHR, None);

    let ptr_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, f32_t);
    let v_pay = b.variable(ptr_pay, None, StorageClass::IncomingRayPayloadKHR, None);

    let c_i0 = b.constant_bit32(i32_t, 0);
    let c_u1 = b.constant_bit32(u32_t, 1);

    let main = b
        .begin_function(void, None, FunctionControl::NONE, fn_t)
        .unwrap();
    b.begin_block(None).unwrap();
    let p_mat = b
        .access_chain(ptr_mat, None, v_srb, [c_i0])
        .unwrap();
    let val = if indexed_access_only {
        let p_col = b
            .access_chain(ptr_col, None, v_srb, [c_i0, c_u1])
            .unwrap();
        let col_val = b.load(col_t, None, p_col, None, []).unwrap();
        let p_elem = b
            .access_chain(ptr_f32, None, v_srb, [c_i0, c_u1, c_u1])
            .unwrap();
        let e_val = b.load(f32_t, None, p_elem, None, []).unwrap();
        let c0 = b.composite_extract(f32_t, None, col_val, [0]).unwrap();
        b.f_add(f32_t, None, c0, e_val).unwrap()
    } else {
        let mat_val = b.load(mat_t, None, p_mat, None, []).unwrap();
        b.composite_extract(f32_t, None, mat_val, [1, 1]).unwrap()
    };
    b.store(v_pay, val, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::ClosestHitKHR, main, "main", [v_pay]);

    let words = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn wave35_all_matrix_shapes_and_layouts_in_shader_record_buffer() {
    for &(cols, rows, stride, ref expected_ty) in &[
        (2u32, 2u32, 8u32, Type::Mat2(atrium_spv_ir::VecElement::F32)),
        (2, 3, 16, Type::Mat2x3(atrium_spv_ir::VecElement::F32)),
        (2, 4, 16, Type::Mat2x4(atrium_spv_ir::VecElement::F32)),
        (3, 2, 8, Type::Mat3x2(atrium_spv_ir::VecElement::F32)),
        (3, 3, 16, Type::Mat3(atrium_spv_ir::VecElement::F32)),
        (4, 2, 8, Type::Mat4x2(atrium_spv_ir::VecElement::F32)),
    ] {
        // Whole-matrix load + access-chain load, column-major std430
        for &indexed in &[false, true] {
            let spv = build_shader_record_matrix_spv(cols, rows, stride, false, indexed);
            let m = translate(&spv).unwrap_or_else(|e| {
                panic!("cols={cols} rows={rows} stride={stride} indexed={indexed} failed: {e:?}")
            });
            let f = &m.functions[0];
            assert!(
                f.blocks[&f.entry_block]
                    .insts
                    .iter()
                    .any(|i| matches!(i.op, Op::Store { .. })),
                "expected Store in IR for {expected_ty:?}"
            );
        }
    }

    // Row-major mat2x3 with MatrixStride=8 (whole-matrix and indexed access)
    for &indexed in &[false, true] {
        let spv = build_shader_record_matrix_spv(2, 3, 8, true, indexed);
        let m = translate(&spv).expect("row-major mat2x3 must translate");
        let f = &m.functions[0];
        let mut offsets = Vec::new();
        for inst in &f.blocks[&f.entry_block].insts {
            if let Op::AccessChain { byte_offset, .. } = inst.op {
                offsets.push(byte_offset);
            }
        }
        if indexed {
            // column 1 scalar offset = 4, element (1, 1) = 8 + 4 = 12.
            assert!(offsets.contains(&4), "expected col 1 offset 4 in {offsets:?}");
            assert!(offsets.contains(&12), "expected row-major (1,1) offset 12 in {offsets:?}");
        } else {
            // Whole matrix row-major decomposes into scalar offsets 0, 8, 16, 4, 12, 20.
            for expected in [0, 4, 8, 12, 16, 20] {
                assert!(offsets.contains(&expected), "missing row-major offset {expected} in {offsets:?}");
            }
        }
    }
}

#[test]
fn wave35_incoming_vs_outgoing_callable_data_preserved() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 4);
    b.capability(Capability::RayTracingKHR);
    b.extension("SPV_KHR_ray_tracing");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let fn_t = b.type_function(void, []);
    let ptr_in = b.type_pointer(None, StorageClass::IncomingCallableDataKHR, u32_t);
    let ptr_out = b.type_pointer(None, StorageClass::CallableDataKHR, u32_t);
    let v_in = b.variable(ptr_in, None, StorageClass::IncomingCallableDataKHR, None);
    let v_out = b.variable(ptr_out, None, StorageClass::CallableDataKHR, None);

    let c1 = b.constant_bit32(u32_t, 1);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let loaded = b.load(u32_t, None, v_in, None, []).unwrap();
    let sum = b.i_add(u32_t, None, loaded, c1).unwrap();
    b.store(v_out, sum, None, []).unwrap();
    b.store(v_in, sum, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::CallableKHR, main, "main", [v_in, v_out]);

    let words = b.module().assemble();
    let spv: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let m = translate_with_options(&spv, &SpvOptions::default()).expect("callable frontend");
    let f = &m.functions[0];
    let mut has_inc = false;
    let mut has_out = false;
    for inst in &f.blocks[&f.entry_block].insts {
        if let Op::Load(v) | Op::Store { ptr: v, .. } = &inst.op {
            if let Type::Pointer(sc, _) = v.ty {
                if sc == IrStorageClass::IncomingCallableData {
                    has_inc = true;
                } else if sc == IrStorageClass::CallableData {
                    has_out = true;
                }
            }
        }
    }
    assert!(has_inc && has_out, "expected both IncomingCallableData and CallableData");
}

#[test]
fn ray_query_indexed_accel_array_and_convert_u_to_accel_lower_in_frontend() {
    use atrium_spv_ir::DescriptorArrayKind;

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 4);
    b.capability(Capability::Shader);
    b.capability(Capability::RayQueryKHR);
    b.capability(Capability::RuntimeDescriptorArray);
    b.extension("SPV_KHR_ray_query");
    b.extension("SPV_EXT_descriptor_indexing");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let uvec2_t = b.type_vector(u32_t, 2);
    let f32_t = b.type_float(32, None);
    let vec3_t = b.type_vector(f32_t, 3);
    let as_t = b.type_acceleration_structure_khr();
    let rq_t = b.type_ray_query_khr();
    let len_500 = b.constant_bit32(u32_t, 500);
    let as_arr_t = b.type_array(as_t, len_500);
    let ptr_as_arr = b.type_pointer(None, StorageClass::UniformConstant, as_arr_t);
    let ptr_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let ptr_rq = b.type_pointer(None, StorageClass::Private, rq_t);

    let ssbo_elem_t = uvec2_t;
    let rt_arr_t = b.type_runtime_array(ssbo_elem_t);
    b.decorate(rt_arr_t, rspirv::spirv::Decoration::ArrayStride, [8u32.into()]);
    let ssbo_struct_t = b.type_struct([rt_arr_t]);
    b.decorate(ssbo_struct_t, rspirv::spirv::Decoration::Block, []);
    b.member_decorate(ssbo_struct_t, 0, rspirv::spirv::Decoration::Offset, [0u32.into()]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct_t);
    let ptr_ssbo_uvec2 = b.type_pointer(None, StorageClass::StorageBuffer, uvec2_t);

    let var_as_arr = b.variable(ptr_as_arr, None, StorageClass::UniformConstant, None);
    b.decorate(var_as_arr, rspirv::spirv::Decoration::DescriptorSet, [0u32.into()]);
    b.decorate(var_as_arr, rspirv::spirv::Decoration::Binding, [0u32.into()]);
    let var_bda = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(var_bda, rspirv::spirv::Decoration::DescriptorSet, [0u32.into()]);
    b.decorate(var_bda, rspirv::spirv::Decoration::Binding, [1u32.into()]);
    let var_rq = b.variable(ptr_rq, None, StorageClass::Private, None);

    let c0 = b.constant_bit32(u32_t, 0);
    let c3 = b.constant_bit32(u32_t, 3);
    b.decorate(c3, rspirv::spirv::Decoration::NonUniform, []);
    let c_ff = b.constant_bit32(u32_t, 0xff);
    let f0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let f1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let orig = b.constant_composite(vec3_t, [f0, f0, f0]);
    let dir = b.constant_composite(vec3_t, [f0, f0, f1]);

    let fn_t = b.type_function(void, []);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p_as = b.access_chain(ptr_as, None, var_as_arr, [c3]).unwrap();
    let h_as = b.load(as_t, None, p_as, None, []).unwrap();
    b.ray_query_initialize_khr(var_rq, h_as, c0, c_ff, orig, f0, dir, f1).unwrap();

    let p_va = b.access_chain(ptr_ssbo_uvec2, None, var_bda, [c0, c3]).unwrap();
    let va_u2 = b.load(uvec2_t, None, p_va, None, []).unwrap();
    let h_bda = b.convert_u_to_acceleration_structure_khr(as_t, None, va_u2).unwrap();
    b.ray_query_initialize_khr(var_rq, h_bda, c0, c_ff, orig, f0, dir, f1).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", [var_as_arr, var_bda, var_rq]);

    let words = b.module().assemble();
    let spv: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let m = translate_with_options(&spv, &SpvOptions::default()).expect("dynamic AS frontend");
    let f = &m.functions[0];
    assert_eq!(f.descriptor_arrays.len(), 1);
    assert_eq!(f.descriptor_arrays[0].kind, DescriptorArrayKind::AccelerationStructure);
    assert_eq!(f.descriptor_arrays[0].array_len, Some(500));

    let insts = &f.blocks[&f.entry_block].insts;
    assert!(insts.iter().any(|i| matches!(i.op, Op::AccelStructHandleIndexed { set: 0, binding: 0, non_uniform: true, .. })));
    assert!(insts.iter().any(|i| matches!(i.op, Op::ConvertUToAccelStruct(_))));
}
