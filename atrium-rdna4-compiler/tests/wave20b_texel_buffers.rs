//! Wave 20B: RDNA4 ISA compile + decode tests for scalar and descriptor-indexed texel buffers.

use atrium_gir::DescriptorArrayKind;
use atrium_rdna4_compiler::{compile, listing};
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, MemoryModel, StorageClass,
};

#[test]
fn rdna4_compiles_scalar_and_nonuniform_texel_buffers_to_1d_image_loads_and_stores() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::SampledBuffer);
    b.capability(Capability::ImageBuffer);
    b.capability(Capability::ShaderNonUniform);
    b.capability(Capability::RuntimeDescriptorArray);
    b.capability(Capability::UniformTexelBufferArrayDynamicIndexing);
    b.capability(Capability::StorageTexelBufferArrayDynamicIndexing);
    b.capability(Capability::UniformTexelBufferArrayNonUniformIndexing);
    b.capability(Capability::StorageTexelBufferArrayNonUniformIndexing);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let v4f32 = b.type_vector(f32_ty, 4);
    let i32_ty = b.type_int(32, 1);
    let u32_ty = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let t_sampled_img = b.type_image(f32_ty, Dim::DimBuffer, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let t_sampled = b.type_sampled_image(t_sampled_img);
    let p_sampled = b.type_pointer(None, StorageClass::UniformConstant, t_sampled);
    let v_scalar_u = b.variable(p_sampled, None, StorageClass::UniformConstant, None);
    b.decorate(v_scalar_u, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(v_scalar_u, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let rarr_sampled = b.type_runtime_array(t_sampled);
    let p_rarr_sampled = b.type_pointer(None, StorageClass::UniformConstant, rarr_sampled);
    let v_arr_u = b.variable(p_rarr_sampled, None, StorageClass::UniformConstant, None);
    b.decorate(v_arr_u, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(v_arr_u, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let t_storage_img = b.type_image(f32_ty, Dim::DimBuffer, 0, 0, 0, 2, ImageFormat::Rgba32f, None);
    let p_storage = b.type_pointer(None, StorageClass::UniformConstant, t_storage_img);
    let rarr_storage = b.type_runtime_array(t_storage_img);
    let p_rarr_storage = b.type_pointer(None, StorageClass::UniformConstant, rarr_storage);
    let v_arr_s = b.variable(p_rarr_storage, None, StorageClass::UniformConstant, None);
    b.decorate(v_arr_s, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(v_arr_s, Decoration::Binding, vec![Operand::LiteralBit32(2)]);

    let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(i32_ty, 0);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let g0 = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let idx = b.bitcast(i32_ty, None, g0).unwrap();

    let s_ld = b.load(t_sampled, None, v_scalar_u, None, vec![]).unwrap();
    let s_im = b.image(t_sampled_img, None, s_ld).unwrap();
    let t0 = b.image_fetch(v4f32, None, s_im, c0, None, vec![]).unwrap();

    let ac_u = b.access_chain(p_sampled, None, v_arr_u, vec![idx]).unwrap();
    let ld_u = b.load(t_sampled, None, ac_u, None, vec![]).unwrap();
    let im_u = b.image(t_sampled_img, None, ld_u).unwrap();
    b.decorate(im_u, Decoration::NonUniform, vec![]);
    let t1 = b.image_fetch(v4f32, None, im_u, idx, None, vec![]).unwrap();
    let sum = b.f_add(v4f32, None, t0, t1).unwrap();

    let ac_s = b.access_chain(p_storage, None, v_arr_s, vec![idx]).unwrap();
    let ld_s = b.load(t_storage_img, None, ac_s, None, vec![]).unwrap();
    b.decorate(ld_s, Decoration::NonUniform, vec![]);
    b.image_write(ld_s, c0, sum, None, vec![]).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![v_scalar_u, v_arr_u, v_arr_s, gid_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [32u32, 1, 1]);
    let spv: Vec<u8> = b
        .module()
        .assemble()
        .into_iter()
        .flat_map(|w| w.to_le_bytes())
        .collect();

    let m = atrium_spv_frontend::translate(&spv).expect("frontend");
    let mut gir = atrium_gir::build::build(&m, 0).expect("gir build");
    atrium_gir::passes::optimize(&mut gir);
    atrium_gir::verify::verify(&gir).expect("gir verify");

    let bin = compile(&gir).expect("rdna4 compile");
    assert!(bin.abi.samplers.is_empty(), "texel buffers need no sampler: {:?}", bin.abi.samplers);
    assert_eq!(bin.abi.images, vec![(0, 0)]);
    assert_eq!(bin.abi.descriptor_arrays.len(), 2);
    assert_eq!(bin.abi.descriptor_arrays[0].kind, DescriptorArrayKind::SampledImage);
    assert_eq!(bin.abi.descriptor_arrays[1].kind, DescriptorArrayKind::StorageImage);

    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error in listing:\n{text}");
    assert!(text.contains("IMAGE_LOAD"), "expected IMAGE_LOAD in:\n{text}");
    assert!(text.contains("IMAGE_STORE"), "expected IMAGE_STORE in:\n{text}");
    assert!(text.contains("V_READFIRSTLANE_B32"), "expected NonUniform waterfall in:\n{text}");
    assert!(text.contains("S_LOAD_B256"), "expected S_LOAD_B256 in:\n{text}");
}
