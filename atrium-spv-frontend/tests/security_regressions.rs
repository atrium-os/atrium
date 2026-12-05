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

    // Cube + Arrayed=1 must fail closed with Unsupported (not silently drop array layer).
    let cube_arr = build_with_image(Dim::DimCube, Operand::LiteralBit32(1));
    assert!(matches!(
        translate(&assemble_bytes(&cube_arr)),
        Err(FrontendError::Unsupported(_))
    ));

    // Dim1D + Arrayed=1 must also fail closed with Unsupported.
    let d1_arr = build_with_image(Dim::Dim1D, Operand::LiteralBit32(1));
    assert!(matches!(
        translate(&assemble_bytes(&d1_arr)),
        Err(FrontendError::Unsupported(_))
    ));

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
