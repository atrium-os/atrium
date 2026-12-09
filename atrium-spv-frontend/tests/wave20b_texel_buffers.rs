//! Wave 20B: texel buffer (`SampledBuffer` / `ImageBuffer`) + descriptor array indexing frontend tests.

use atrium_spv_frontend::translate;
use atrium_spv_ir::{DescriptorArrayKind, ImageDimensionality, Op, Type};
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, Capability, Decoration, Dim, ExecutionMode, ExecutionModel, FunctionControl,
    ImageFormat, MemoryModel, StorageClass,
};

fn assemble(b: rspirv::dr::Builder) -> Vec<u8> {
    b.module()
        .assemble()
        .into_iter()
        .flat_map(|w| w.to_le_bytes())
        .collect()
}

fn build_texel_buffer_scalar_and_indexed_cs(non_uniform_on_op_image: bool) -> Vec<u8> {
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
    let void_fn = b.type_function(void, vec![]);

    // Scalar SampledBuffer (set 0, binding 0) + scalar ImageBuffer (set 0, binding 1)
    let t_sampled_buf_img = b.type_image(f32_ty, Dim::DimBuffer, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let t_sampled_buf = b.type_sampled_image(t_sampled_buf_img);
    let p_scalar_sampled = b.type_pointer(None, StorageClass::UniformConstant, t_sampled_buf);
    let scalar_sampled = b.variable(p_scalar_sampled, None, StorageClass::UniformConstant, None);
    b.decorate(scalar_sampled, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(scalar_sampled, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let t_storage_buf_img = b.type_image(f32_ty, Dim::DimBuffer, 0, 0, 0, 2, ImageFormat::Rgba32f, None);
    let p_scalar_storage = b.type_pointer(None, StorageClass::UniformConstant, t_storage_buf_img);
    let scalar_storage = b.variable(p_scalar_storage, None, StorageClass::UniformConstant, None);
    b.decorate(scalar_storage, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(scalar_storage, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    // Descriptor array of SampledBuffer (set 0, binding 2) + array of ImageBuffer (set 0, binding 3)
    let rarr_sampled = b.type_runtime_array(t_sampled_buf);
    let p_rarr_sampled = b.type_pointer(None, StorageClass::UniformConstant, rarr_sampled);
    let arr_sampled = b.variable(p_rarr_sampled, None, StorageClass::UniformConstant, None);
    b.decorate(arr_sampled, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(arr_sampled, Decoration::Binding, vec![Operand::LiteralBit32(2)]);

    let rarr_storage = b.type_runtime_array(t_storage_buf_img);
    let p_rarr_storage = b.type_pointer(None, StorageClass::UniformConstant, rarr_storage);
    let arr_storage = b.variable(p_rarr_storage, None, StorageClass::UniformConstant, None);
    b.decorate(arr_storage, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(arr_storage, Decoration::Binding, vec![Operand::LiteralBit32(3)]);

    let c0 = b.constant_bit32(i32_ty, 0);
    let c1 = b.constant_bit32(i32_ty, 1);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    // Scalar texelFetch(samplerBuffer) & imageStore(imageBuffer)
    let sc_ld = b.load(t_sampled_buf, None, scalar_sampled, None, vec![]).unwrap();
    let sc_img = b.image(t_sampled_buf_img, None, sc_ld).unwrap();
    let t0 = b.image_fetch(v4f32, None, sc_img, c0, None, vec![]).unwrap();
    let st_ld = b.load(t_storage_buf_img, None, scalar_storage, None, vec![]).unwrap();
    b.image_write(st_ld, c0, t0, None, vec![]).unwrap();

    // Indexed texelFetch(samplerBuffer[]) + OpImage + imageStore(imageBuffer[])
    let ac_sampled = b.access_chain(p_scalar_sampled, None, arr_sampled, vec![c1]).unwrap();
    let ld_sampled = b.load(t_sampled_buf, None, ac_sampled, None, vec![]).unwrap();
    let ex_img = b.image(t_sampled_buf_img, None, ld_sampled).unwrap();
    if non_uniform_on_op_image {
        b.decorate(ex_img, Decoration::NonUniform, vec![]);
    }
    let t1 = b.image_fetch(v4f32, None, ex_img, c0, None, vec![]).unwrap();

    let ac_storage = b.access_chain(p_scalar_storage, None, arr_storage, vec![c1]).unwrap();
    let ld_storage = b.load(t_storage_buf_img, None, ac_storage, None, vec![]).unwrap();
    if non_uniform_on_op_image {
        b.decorate(ld_storage, Decoration::NonUniform, vec![]);
    }
    b.image_write(ld_storage, c0, t1, None, vec![]).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![scalar_sampled, scalar_storage, arr_sampled, arr_storage],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);
    assemble(b)
}

#[test]
fn frontend_classifies_texel_buffer_arrays_and_propagates_op_image_non_uniform() {
    let spv = build_texel_buffer_scalar_and_indexed_cs(true);
    let m = translate(&spv).expect("texel buffer shader should translate");
    let f = &m.functions[0];

    let arr_sampled = f
        .descriptor_arrays
        .iter()
        .find(|d| (d.set, d.binding) == (0, 2))
        .expect("samplerBuffer array must be registered");
    assert_eq!(arr_sampled.kind, DescriptorArrayKind::SampledImage);

    let arr_storage = f
        .descriptor_arrays
        .iter()
        .find(|d| (d.set, d.binding) == (0, 3))
        .expect("imageBuffer array must be registered");
    assert_eq!(arr_storage.kind, DescriptorArrayKind::StorageImage);

    let mut seen_nu_sampled = false;
    let mut seen_nu_storage = false;
    for blk in f.blocks.values() {
        for inst in &blk.insts {
            if let Op::ImageHandleIndexed {
                set: 0,
                binding,
                non_uniform,
                ..
            } = &inst.op
            {
                if *binding == 2 && *non_uniform {
                    assert_eq!(
                        inst.result.as_ref().map(|v| &v.ty),
                        Some(&Type::Image(ImageDimensionality::Buffer))
                    );
                    seen_nu_sampled = true;
                }
                if *binding == 3 && *non_uniform {
                    seen_nu_storage = true;
                }
            }
        }
    }
    assert!(seen_nu_sampled, "OpDecorate NonUniform on OpImage must propagate");
    assert!(seen_nu_storage, "OpDecorate NonUniform on OpLoad must propagate");
}

#[test]
fn storage_image_extended_formats_r16ui_translates() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::StorageImageExtendedFormats);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let void_fn = b.type_function(void, vec![]);
    let t_r16ui = b.type_image(u32_ty, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::R16ui, None);
    let p_img = b.type_pointer(None, StorageClass::UniformConstant, t_r16ui);
    let img_var = b.variable(p_img, None, StorageClass::UniformConstant, None);
    b.decorate(img_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(img_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let f = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, f, "main", vec![]);
    b.execution_mode(f, ExecutionMode::LocalSize, vec![1, 1, 1]);

    let bytes = assemble(b);
    let m = translate(&bytes).expect("StorageImageExtendedFormats r16ui shader should translate");
    assert_eq!(m.functions.len(), 1);
}
