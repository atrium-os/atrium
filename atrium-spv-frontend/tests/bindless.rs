//! Integration tests for descriptor indexing (`VK_EXT_descriptor_indexing`),
//! `NonUniform` propagation, and `BuiltinKind::DrawIndex` in `atrium-spv-frontend`.

use atrium_spv_frontend::translate;
use atrium_spv_ir::{BuiltinKind, DescriptorArrayKind, IndexedAtomicOp, Op};
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Operand};
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, MemoryModel, Scope, StorageClass,
};

fn assemble(b: Builder) -> Vec<u8> {
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}

#[test]
fn translates_draw_index_builtin_in_vertex_shader() {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::DrawParameters);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let vec4_ty = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32_ty);
    let draw_idx_var = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(
        draw_idx_var,
        Decoration::BuiltIn,
        vec![Operand::BuiltIn(BuiltIn::DrawIndex)],
    );

    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4_ty);
    let pos_var = b.variable(ptr_out_vec4, None, StorageClass::Output, None);
    b.decorate(
        pos_var,
        Decoration::BuiltIn,
        vec![Operand::BuiltIn(BuiltIn::Position)],
    );

    let main = b
        .begin_function(void, None, FunctionControl::NONE, void_fn)
        .unwrap();
    b.begin_block(None).unwrap();
    let di = b.load(i32_ty, None, draw_idx_var, None, vec![]).unwrap();
    let di_f = b.convert_s_to_f(f32_ty, None, di).unwrap();
    let zero_f = b.constant_bit32(f32_ty, 0);
    let one_f = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let pos = b
        .composite_construct(vec4_ty, None, vec![di_f, zero_f, zero_f, one_f])
        .unwrap();
    b.store(pos_var, pos, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Vertex, main, "main", vec![draw_idx_var, pos_var]);

    let module = translate(&assemble(b)).expect("DrawIndex vertex shader should translate");
    let func = &module.functions[0];
    let entry = func.blocks.get(&func.entry_block).unwrap();
    assert!(
        entry
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::LoadBuiltin(BuiltinKind::DrawIndex))),
        "expected LoadBuiltin(DrawIndex)"
    );
}

#[test]
fn translates_runtime_ssbo_array_load_store_atomic_and_nonuniform() {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::RuntimeDescriptorArray);
    b.capability(Capability::StorageBufferArrayNonUniformIndexing);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    // struct Buf { uint head; uint data[]; };
    let rt_u32 = b.type_runtime_array(u32_ty);
    b.decorate(rt_u32, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let buf_struct = b.type_struct(vec![u32_ty, rt_u32]);
    b.decorate(buf_struct, Decoration::Block, vec![]);
    b.member_decorate(buf_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    b.member_decorate(buf_struct, 1, Decoration::Offset, vec![Operand::LiteralBit32(4)]);

    let rt_bufs = b.type_runtime_array(buf_struct);
    let ptr_buf_arr = b.type_pointer(None, StorageClass::StorageBuffer, rt_bufs);
    let ptr_buf = b.type_pointer(None, StorageClass::StorageBuffer, buf_struct);
    let ptr_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);

    let bufs_var = b.variable(ptr_buf_arr, None, StorageClass::StorageBuffer, None);
    b.decorate(bufs_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(bufs_var, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c_scope = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_sem = b.constant_bit32(u32_ty, 0);

    let main = b
        .begin_function(void, None, FunctionControl::NONE, void_fn)
        .unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let idx_raw = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let idx_nu = b.copy_object(u32_ty, None, idx_raw).unwrap();
    b.decorate(idx_nu, Decoration::NonUniform, vec![]);

    // Direct access chain into bufs[idx_nu].data[1] (offset 4 + 4 = 8)
    let p_data = b
        .access_chain(ptr_u32, None, bufs_var, vec![idx_nu, c1, c1])
        .unwrap();
    let loaded = b.load(u32_ty, None, p_data, None, vec![]).unwrap();

    // Chained access chain from uniform index -> head atomic + store
    let p_buf = b.access_chain(ptr_buf, None, bufs_var, vec![c0]).unwrap();
    let p_head = b.access_chain(ptr_u32, None, p_buf, vec![c0]).unwrap();
    let old = b
        .atomic_i_add(u32_ty, None, p_head, c_scope, c_sem, loaded)
        .unwrap();
    b.store(p_data, old, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![bufs_var, gid_var]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let module = translate(&assemble(b)).expect("indexed SSBO array should translate");
    let func = &module.functions[0];
    assert_eq!(func.descriptor_arrays.len(), 1);
    assert_eq!(func.descriptor_arrays[0].kind, DescriptorArrayKind::Buffer);
    assert_eq!(func.descriptor_arrays[0].array_len, None);

    let insts = &func.blocks.get(&func.entry_block).unwrap().insts;
    assert!(insts.iter().any(|i| matches!(
        i.op,
        Op::LoadIndexed { set: 0, binding: 1, non_uniform: true, .. }
    )));
    assert!(insts.iter().any(|i| matches!(
        i.op,
        Op::AtomicIndexed { op: IndexedAtomicOp::IAdd, set: 0, binding: 1, non_uniform: false, .. }
    )));
    assert!(insts.iter().any(|i| matches!(
        i.op,
        Op::StoreIndexed { set: 0, binding: 1, non_uniform: true, .. }
    )));
}

#[test]
fn translates_sized_image_and_sampled_image_arrays_with_nonuniform_propagation() {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::SampledImageArrayDynamicIndexing);
    b.capability(Capability::SampledImageArrayNonUniformIndexing);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let vec2_ty = b.type_vector(f32_ty, 2);
    let vec4_ty = b.type_vector(f32_ty, 4);
    let uvec3 = b.type_vector(u32_ty, 3);
    let ivec2 = b.type_vector(i32_ty, 2);
    let void_fn = b.type_function(void, vec![]);

    let img_sampled_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let si_ty = b.type_sampled_image(img_sampled_ty);
    let c4 = b.constant_bit32(u32_ty, 4);
    let si_arr_ty = b.type_array(si_ty, c4);
    let ptr_si_arr = b.type_pointer(None, StorageClass::UniformConstant, si_arr_ty);
    let ptr_si = b.type_pointer(None, StorageClass::UniformConstant, si_ty);
    let si_var = b.variable(ptr_si_arr, None, StorageClass::UniformConstant, None);
    b.decorate(si_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(si_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let storage_img_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba32f, None);
    let img_arr_ty = b.type_array(storage_img_ty, c4);
    let ptr_img_arr = b.type_pointer(None, StorageClass::UniformConstant, img_arr_ty);
    let ptr_img = b.type_pointer(None, StorageClass::UniformConstant, storage_img_ty);
    let img_var = b.variable(ptr_img_arr, None, StorageClass::UniformConstant, None);
    b.decorate(img_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(img_var, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );

    let uv = {
        let half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
        b.constant_composite(vec2_ty, vec![half, half])
    };
    let i0 = b.constant_bit32(i32_ty, 0);
    let icoord = b.constant_composite(ivec2, vec![i0, i0]);
    let zero_lod = b.constant_bit32(f32_ty, 0);

    let main = b
        .begin_function(void, None, FunctionControl::NONE, void_fn)
        .unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let idx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();

    // Decorate AccessChain result NonUniform for sampled image array
    let si_ptr = b.access_chain(ptr_si, None, si_var, vec![idx]).unwrap();
    b.decorate(si_ptr, Decoration::NonUniform, vec![]);
    let si_val = b.load(si_ty, None, si_ptr, None, vec![]).unwrap();
    let texel = b
        .image_sample_explicit_lod(
            vec4_ty,
            None,
            si_val,
            uv,
            rspirv::spirv::ImageOperands::LOD,
            vec![Operand::IdRef(zero_lod)],
        )
        .unwrap();

    // Decorate Load result NonUniform for storage image array
    let img_ptr = b.access_chain(ptr_img, None, img_var, vec![idx]).unwrap();
    let img_val = b.load(storage_img_ty, None, img_ptr, None, vec![]).unwrap();
    b.decorate(img_val, Decoration::NonUniform, vec![]);
    b.image_write(img_val, icoord, texel, None, vec![]).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![si_var, img_var, gid_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let module = translate(&assemble(b)).expect("sized image arrays should translate");
    let func = &module.functions[0];
    assert_eq!(func.descriptor_arrays.len(), 2);
    assert_eq!(
        func.descriptor_arrays[0].kind,
        DescriptorArrayKind::CombinedImageSampler
    );
    assert_eq!(func.descriptor_arrays[0].array_len, Some(4));
    assert_eq!(
        func.descriptor_arrays[1].kind,
        DescriptorArrayKind::StorageImage
    );
    assert_eq!(func.descriptor_arrays[1].array_len, Some(4));
    assert_eq!(module.uniforms.len(), 2);
    assert!(module.uniforms.iter().all(|u| u.array_len == Some(4)));

    let insts = &func.blocks.get(&func.entry_block).unwrap().insts;
    let nu_handles: Vec<_> = insts
        .iter()
        .filter_map(|i| match &i.op {
            Op::ImageHandleIndexed {
                binding,
                non_uniform,
                ..
            } => Some((*binding, *non_uniform)),
            _ => None,
        })
        .collect();
    assert_eq!(nu_handles, vec![(0, true), (1, true)]);
}

#[test]
fn op_type_array_64bit_length_does_not_truncate_to_u32() {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::RuntimeDescriptorArray);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let u64_ty = b.type_int(64, 0);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let len_64 = b.constant_bit64(u64_ty, 0x1_0000_0004);
    let arr_u32 = b.type_array(u32_ty, len_64);
    b.decorate(arr_u32, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let buf_struct = b.type_struct(vec![arr_u32]);
    b.decorate(buf_struct, Decoration::Block, vec![]);
    b.member_decorate(buf_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);

    let rt_bufs = b.type_runtime_array(buf_struct);
    let ptr_buf_arr = b.type_pointer(None, StorageClass::StorageBuffer, rt_bufs);
    let ptr_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);

    let bufs_var = b.variable(ptr_buf_arr, None, StorageClass::StorageBuffer, None);
    b.decorate(bufs_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(bufs_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_ty, 0);
    let c5 = b.constant_bit32(u32_ty, 5);

    let main = b
        .begin_function(void, None, FunctionControl::NONE, void_fn)
        .unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let dyn_idx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();

    // Constant index 5 (> truncated u32 length 4): must NOT fail with "past the end of an array of 4 elements".
    let p_const = b
        .access_chain(ptr_u32, None, bufs_var, vec![c0, c0, c5])
        .unwrap();
    let v_const = b.load(u32_ty, None, p_const, None, vec![]).unwrap();

    // Dynamic index: must NOT emit a clamp against truncated length 4 (ConstInt 3 / Select).
    let p_dyn = b
        .access_chain(ptr_u32, None, bufs_var, vec![c0, c0, dyn_idx])
        .unwrap();
    b.store(p_dyn, v_const, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![bufs_var, gid_var]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let module = translate(&assemble(b)).expect("64-bit OpTypeArray length must not truncate to u32(4)");
    let func = &module.functions[0];
    let insts = &func.blocks.get(&func.entry_block).unwrap().insts;

    let load_offset_id = insts
        .iter()
        .find_map(|i| match &i.op {
            Op::LoadIndexed { offset, .. } => Some(offset.id),
            _ => None,
        })
        .expect("expected LoadIndexed");
    let has_offset_20 = insts.iter().any(|i| {
        i.result.as_ref().is_some_and(|r| r.id == load_offset_id)
            && matches!(i.op, Op::ConstInt { value: 20, .. })
    });
    assert!(has_offset_20, "constant index 5 with stride 4 must produce byte offset 20");

    assert!(
        !insts.iter().any(|i| matches!(i.op, Op::Select { .. })),
        "dynamic index must not be clamped against truncated length 4"
    );
}

#[test]
fn copy_object_nonuniform_promotes_indexed_image_handle() {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::StorageImageArrayDynamicIndexing);
    b.capability(Capability::StorageImageArrayNonUniformIndexing);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let vec4_ty = b.type_vector(f32_ty, 4);
    let uvec3 = b.type_vector(u32_ty, 3);
    let ivec2 = b.type_vector(i32_ty, 2);
    let void_fn = b.type_function(void, vec![]);

    let c4 = b.constant_bit32(u32_ty, 4);
    let storage_img_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba32f, None);
    let img_arr_ty = b.type_array(storage_img_ty, c4);
    let ptr_img_arr = b.type_pointer(None, StorageClass::UniformConstant, img_arr_ty);
    let ptr_img = b.type_pointer(None, StorageClass::UniformConstant, storage_img_ty);
    let img_var = b.variable(ptr_img_arr, None, StorageClass::UniformConstant, None);
    b.decorate(img_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(img_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );

    let i0 = b.constant_bit32(i32_ty, 0);
    let icoord = b.constant_composite(ivec2, vec![i0, i0]);

    let main = b
        .begin_function(void, None, FunctionControl::NONE, void_fn)
        .unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let idx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();

    // Load handle without NonUniform, then decorate OpCopyObject result NonUniform.
    let img_ptr = b.access_chain(ptr_img, None, img_var, vec![idx]).unwrap();
    let img_val = b.load(storage_img_ty, None, img_ptr, None, vec![]).unwrap();
    let img_copy = b.copy_object(storage_img_ty, None, img_val).unwrap();
    b.decorate(img_copy, Decoration::NonUniform, vec![]);

    let texel = b
        .image_read(vec4_ty, None, img_copy, icoord, None, vec![])
        .unwrap();
    b.image_write(img_copy, icoord, texel, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![img_var, gid_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let module = translate(&assemble(b)).expect("OpCopyObject NonUniform on indexed image should translate");
    let func = &module.functions[0];
    let insts = &func.blocks.get(&func.entry_block).unwrap().insts;

    let handles: Vec<(atrium_spv_ir::ValueId, bool)> = insts
        .iter()
        .filter_map(|i| match &i.op {
            Op::ImageHandleIndexed { non_uniform, .. } => {
                i.result.as_ref().map(|r| (r.id, *non_uniform))
            }
            _ => None,
        })
        .collect();
    assert_eq!(handles.len(), 2, "expected original handle + promoted copy: {handles:?}");
    assert!(!handles[0].1, "original handle should remain non_uniform=false");
    assert!(handles[1].1, "OpCopyObject with NonUniform must promote handle to non_uniform=true");
    assert_ne!(handles[0].0, handles[1].0);

    let promoted_id = handles[1].0;
    let read_img = insts.iter().find_map(|i| match &i.op {
        Op::ImageRead { image, .. } => Some(image.id),
        _ => None,
    });
    assert_eq!(read_img, Some(promoted_id));
    let write_img = insts.iter().find_map(|i| match &i.op {
        Op::ImageWrite { image, .. } => Some(image.id),
        _ => None,
    });
    assert_eq!(write_img, Some(promoted_id));
}
