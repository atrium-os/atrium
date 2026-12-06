//! Frontend tests for Multiview (`BuiltIn::ViewIndex`) and Subpass Input Attachments
//! (`Dim::SubpassData`, `Capability::InputAttachment`, `Decoration::InputAttachmentIndex`).

use atrium_spv_frontend::{translate, FrontendError};
use atrium_spv_ir::{BuiltinKind, ImageDimensionality, Op, Type};
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, ImageOperands, MemoryModel, StorageClass,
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
fn frontend_multiview_view_index_vertex_and_fragment() {
    // Vertex shader reading BuiltIn::ViewIndex.
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::MultiView);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let i32_ty = b.type_int(32, 1);
        let f32_ty = b.type_float(32, None);
        let vec4 = b.type_vector(f32_ty, 4);
        let void_fn = b.type_function(void, vec![]);

        let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32_ty);
        let vi_var = b.variable(ptr_in_i32, None, StorageClass::Input, None);
        b.decorate(vi_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::ViewIndex)]);

        let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, vec4);
        let pos_var = b.variable(ptr_out_v4, None, StorageClass::Output, None);
        b.decorate(pos_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);

        let f_zero = b.constant_bit32(f32_ty, 0.0f32.to_bits());
        let f_one = b.constant_bit32(f32_ty, 1.0f32.to_bits());

        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let vi = b.load(i32_ty, None, vi_var, None, vec![]).unwrap();
        let vif = b.convert_s_to_f(f32_ty, None, vi).unwrap();
        let pos = b.composite_construct(vec4, None, vec![vif, f_zero, f_zero, f_one]).unwrap();
        b.store(pos_var, pos, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Vertex, main, "main", vec![vi_var, pos_var]);

        let module = translate(&assemble_bytes(b)).expect("VS ViewIndex must translate");
        let insts = &module.functions[0].blocks[&module.functions[0].entry_block].insts;
        assert!(insts.iter().any(|i| matches!(i.op, Op::LoadBuiltin(BuiltinKind::ViewIndex))));
    }

    // Fragment shader reading BuiltIn::ViewIndex (u32).
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::MultiView);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let u32_ty = b.type_int(32, 0);
        let f32_ty = b.type_float(32, None);
        let vec4 = b.type_vector(f32_ty, 4);
        let void_fn = b.type_function(void, vec![]);

        let ptr_in_u32 = b.type_pointer(None, StorageClass::Input, u32_ty);
        let vi_var = b.variable(ptr_in_u32, None, StorageClass::Input, None);
        b.decorate(vi_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::ViewIndex)]);

        let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, vec4);
        let col_var = b.variable(ptr_out_v4, None, StorageClass::Output, None);
        b.decorate(col_var, Decoration::Location, vec![Operand::LiteralBit32(0)]);

        let f_one = b.constant_bit32(f32_ty, 1.0f32.to_bits());

        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let vi = b.load(u32_ty, None, vi_var, None, vec![]).unwrap();
        let vif = b.convert_u_to_f(f32_ty, None, vi).unwrap();
        let col = b.composite_construct(vec4, None, vec![vif, vif, vif, f_one]).unwrap();
        b.store(col_var, col, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![vi_var, col_var]);

        let module = translate(&assemble_bytes(b)).expect("FS ViewIndex must translate");
        let insts = &module.functions[0].blocks[&module.functions[0].entry_block].insts;
        assert!(insts.iter().any(|i| matches!(i.op, Op::LoadBuiltin(BuiltinKind::ViewIndex))));
    }
}

#[test]
fn frontend_subpass_data_fragment_and_msaa() {
    // Standard subpassInput (ms=0, sampled=2, depth=0, arrayed=0)
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::InputAttachment);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let i32_ty = b.type_int(32, 1);
        let f32_ty = b.type_float(32, None);
        let ivec2 = b.type_vector(i32_ty, 2);
        let vec4 = b.type_vector(f32_ty, 4);
        let void_fn = b.type_function(void, vec![]);

        let subpass_ty = b.type_image(f32_ty, Dim::DimSubpassData, 0, 0, 0, 2, ImageFormat::Unknown, None);
        let ptr_subpass = b.type_pointer(None, StorageClass::UniformConstant, subpass_ty);
        let sub_var = b.variable(ptr_subpass, None, StorageClass::UniformConstant, None);
        b.decorate(sub_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(2)]);
        b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(0)]);

        let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, vec4);
        let col_var = b.variable(ptr_out_v4, None, StorageClass::Output, None);
        b.decorate(col_var, Decoration::Location, vec![Operand::LiteralBit32(0)]);

        let c0 = b.constant_bit32(i32_ty, 0);
        let off = b.constant_composite(ivec2, vec![c0, c0]);

        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
        let tex = b.image_read(vec4, None, img, off, None, vec![]).unwrap();
        b.store(col_var, tex, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![sub_var, col_var]);

        let module = translate(&assemble_bytes(b)).expect("Fragment SubpassData OpImageRead must translate");
        assert_eq!(module.uniforms.len(), 1);
        assert_eq!((module.uniforms[0].set, module.uniforms[0].binding), (0, 2));
        assert_eq!(module.uniforms[0].ty, Type::Image(ImageDimensionality::SubpassData));
        let insts = &module.functions[0].blocks[&module.functions[0].entry_block].insts;
        assert!(insts.iter().any(|i| matches!(
            &i.op,
            Op::ImageRead { image, .. } if image.ty == Type::Image(ImageDimensionality::SubpassData)
        )));
    }

    // Multisampled subpassInputMS (ms=1, sampled=0) with ImageOperands::SAMPLE
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::InputAttachment);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let i32_ty = b.type_int(32, 1);
        let f32_ty = b.type_float(32, None);
        let ivec2 = b.type_vector(i32_ty, 2);
        let vec4 = b.type_vector(f32_ty, 4);
        let void_fn = b.type_function(void, vec![]);

        let subpass_ty = b.type_image(f32_ty, Dim::DimSubpassData, 0, 0, 1, 0, ImageFormat::Unknown, None);
        let ptr_subpass = b.type_pointer(None, StorageClass::UniformConstant, subpass_ty);
        let sub_var = b.variable(ptr_subpass, None, StorageClass::UniformConstant, None);
        b.decorate(sub_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(1)]);
        b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(1)]);

        let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, vec4);
        let col_var = b.variable(ptr_out_v4, None, StorageClass::Output, None);
        b.decorate(col_var, Decoration::Location, vec![Operand::LiteralBit32(0)]);

        let c0 = b.constant_bit32(i32_ty, 0);
        let c1 = b.constant_bit32(i32_ty, 1);
        let off = b.constant_composite(ivec2, vec![c0, c0]);

        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
        let tex = b
            .image_read(
                vec4,
                None,
                img,
                off,
                Some(ImageOperands::SAMPLE),
                vec![Operand::IdRef(c1)],
            )
            .unwrap();
        b.store(col_var, tex, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![sub_var, col_var]);

        let module = translate(&assemble_bytes(b)).expect("Fragment MS SubpassData must translate");
        let insts = &module.functions[0].blocks[&module.functions[0].entry_block].insts;
        assert!(insts.iter().any(|i| matches!(
            &i.op,
            Op::ImageFetch { image, sample: Some(_), .. } if image.ty == Type::Image(ImageDimensionality::SubpassDataMs)
        )));
    }
}

#[test]
fn frontend_subpass_data_rejects_invalid_shapes_and_non_fragment() {
    // 1. Arrayed SubpassData must be rejected.
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::InputAttachment);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let f32_ty = b.type_float(32, None);
        let void_fn = b.type_function(void, vec![]);
        let _bad = b.type_image(f32_ty, Dim::DimSubpassData, 0, 1, 0, 2, ImageFormat::Unknown, None);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![]);
        let err = translate(&assemble_bytes(b)).expect_err("arrayed SubpassData must fail");
        assert!(matches!(err, FrontendError::Unsupported(_)), "got {err:?}");
    }

    // 2. Depth=1 SubpassData must be rejected.
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::InputAttachment);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let f32_ty = b.type_float(32, None);
        let void_fn = b.type_function(void, vec![]);
        let _bad = b.type_image(f32_ty, Dim::DimSubpassData, 1, 0, 0, 2, ImageFormat::Unknown, None);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![]);
        let err = translate(&assemble_bytes(b)).expect_err("depth SubpassData must fail");
        assert!(matches!(err, FrontendError::Unsupported(_)), "got {err:?}");
    }

    // 3. Negative InputAttachmentIndex must be rejected cleanly.
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::InputAttachment);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let f32_ty = b.type_float(32, None);
        let void_fn = b.type_function(void, vec![]);
        let subpass_ty = b.type_image(f32_ty, Dim::DimSubpassData, 0, 0, 0, 2, ImageFormat::Unknown, None);
        let ptr_subpass = b.type_pointer(None, StorageClass::UniformConstant, subpass_ty);
        let sub_var = b.variable(ptr_subpass, None, StorageClass::UniformConstant, None);
        b.decorate(sub_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(u32::MAX)]);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![sub_var]);
        let err = translate(&assemble_bytes(b)).expect_err("negative InputAttachmentIndex must fail");
        assert!(matches!(err, FrontendError::Malformed(_)), "got {err:?}");
    }

    // 4. SubpassData OpImageRead in Compute stage must be rejected.
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::InputAttachment);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let i32_ty = b.type_int(32, 1);
        let f32_ty = b.type_float(32, None);
        let ivec2 = b.type_vector(i32_ty, 2);
        let vec4 = b.type_vector(f32_ty, 4);
        let void_fn = b.type_function(void, vec![]);

        let subpass_ty = b.type_image(f32_ty, Dim::DimSubpassData, 0, 0, 0, 2, ImageFormat::Unknown, None);
        let ptr_subpass = b.type_pointer(None, StorageClass::UniformConstant, subpass_ty);
        let sub_var = b.variable(ptr_subpass, None, StorageClass::UniformConstant, None);
        b.decorate(sub_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(0)]);

        let c0 = b.constant_bit32(i32_ty, 0);
        let off = b.constant_composite(ivec2, vec![c0, c0]);

        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
        let _tex = b.image_read(vec4, None, img, off, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, main, "main", vec![sub_var]);
        b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

        let err = translate(&assemble_bytes(b)).expect_err("SubpassData in Compute must fail");
        assert!(matches!(err, FrontendError::Unsupported(_)), "got {err:?}");
    }
}

#[test]
fn frontend_subpass_data_ms_and_operand_and_op_validation() {
    // 1. MS=0 SubpassData with ImageOperands::SAMPLE must fail.
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::InputAttachment);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let i32_ty = b.type_int(32, 1);
        let f32_ty = b.type_float(32, None);
        let ivec2 = b.type_vector(i32_ty, 2);
        let vec4 = b.type_vector(f32_ty, 4);
        let void_fn = b.type_function(void, vec![]);
        let subpass_ty = b.type_image(f32_ty, Dim::DimSubpassData, 0, 0, 0, 2, ImageFormat::Unknown, None);
        let ptr_subpass = b.type_pointer(None, StorageClass::UniformConstant, subpass_ty);
        let sub_var = b.variable(ptr_subpass, None, StorageClass::UniformConstant, None);
        b.decorate(sub_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(0)]);
        let c0 = b.constant_bit32(i32_ty, 0);
        let off = b.constant_composite(ivec2, vec![c0, c0]);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
        let _tex = b.image_read(vec4, None, img, off, Some(ImageOperands::SAMPLE), vec![Operand::IdRef(c0)]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![sub_var]);
        let err = translate(&assemble_bytes(b)).expect_err("MS=0 with SAMPLE must fail");
        assert!(matches!(err, FrontendError::Unsupported(_)), "got {err:?}");
    }

    // 2. MS=1 SubpassDataMs without ImageOperands::SAMPLE must fail.
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::InputAttachment);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let i32_ty = b.type_int(32, 1);
        let f32_ty = b.type_float(32, None);
        let ivec2 = b.type_vector(i32_ty, 2);
        let vec4 = b.type_vector(f32_ty, 4);
        let void_fn = b.type_function(void, vec![]);
        let subpass_ty = b.type_image(f32_ty, Dim::DimSubpassData, 0, 0, 1, 2, ImageFormat::Unknown, None);
        let ptr_subpass = b.type_pointer(None, StorageClass::UniformConstant, subpass_ty);
        let sub_var = b.variable(ptr_subpass, None, StorageClass::UniformConstant, None);
        b.decorate(sub_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(0)]);
        let c0 = b.constant_bit32(i32_ty, 0);
        let off = b.constant_composite(ivec2, vec![c0, c0]);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
        let _tex = b.image_read(vec4, None, img, off, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![sub_var]);
        let err = translate(&assemble_bytes(b)).expect_err("MS=1 without SAMPLE must fail");
        assert!(matches!(err, FrontendError::Malformed(_)), "got {err:?}");
    }

    // 3. MS=1 SubpassDataMs with non-integer Sample operand must fail.
    {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::InputAttachment);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let i32_ty = b.type_int(32, 1);
        let f32_ty = b.type_float(32, None);
        let ivec2 = b.type_vector(i32_ty, 2);
        let vec4 = b.type_vector(f32_ty, 4);
        let void_fn = b.type_function(void, vec![]);
        let subpass_ty = b.type_image(f32_ty, Dim::DimSubpassData, 0, 0, 1, 2, ImageFormat::Unknown, None);
        let ptr_subpass = b.type_pointer(None, StorageClass::UniformConstant, subpass_ty);
        let sub_var = b.variable(ptr_subpass, None, StorageClass::UniformConstant, None);
        b.decorate(sub_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(0)]);
        let c0 = b.constant_bit32(i32_ty, 0);
        let f0 = b.constant_bit32(f32_ty, 0.0f32.to_bits());
        let off = b.constant_composite(ivec2, vec![c0, c0]);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
        let _tex = b.image_read(vec4, None, img, off, Some(ImageOperands::SAMPLE), vec![Operand::IdRef(f0)]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![sub_var]);
        let err = translate(&assemble_bytes(b)).expect_err("MS=1 with f32 SAMPLE must fail");
        assert!(matches!(err, FrontendError::Malformed(_)), "got {err:?}");
    }

    // 4. OpImageRead with Bias (without Lod) and invalid SubpassData operands (Lod/Offset/Grad/MinLod) must fail.
    for bad_op in [
        ImageOperands::BIAS,
        ImageOperands::LOD,
        ImageOperands::OFFSET,
        ImageOperands::GRAD,
        ImageOperands::MIN_LOD,
    ] {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.capability(Capability::InputAttachment);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let i32_ty = b.type_int(32, 1);
        let f32_ty = b.type_float(32, None);
        let ivec2 = b.type_vector(i32_ty, 2);
        let vec4 = b.type_vector(f32_ty, 4);
        let void_fn = b.type_function(void, vec![]);
        let subpass_ty = b.type_image(f32_ty, Dim::DimSubpassData, 0, 0, 0, 2, ImageFormat::Unknown, None);
        let ptr_subpass = b.type_pointer(None, StorageClass::UniformConstant, subpass_ty);
        let sub_var = b.variable(ptr_subpass, None, StorageClass::UniformConstant, None);
        b.decorate(sub_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
        b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(0)]);
        let c0 = b.constant_bit32(i32_ty, 0);
        let off = b.constant_composite(ivec2, vec![c0, c0]);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
        let args = if bad_op == ImageOperands::GRAD {
            vec![Operand::IdRef(off), Operand::IdRef(off)]
        } else {
            vec![Operand::IdRef(c0)]
        };
        let _tex = b.image_read(vec4, None, img, off, Some(bad_op), args).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![sub_var]);
        let err = translate(&assemble_bytes(b)).expect_err("invalid ImageOperands on SubpassData must fail");
        assert!(matches!(err, FrontendError::Unsupported(_)), "bad_op={bad_op:?} got {err:?}");
    }

    // 5. Storage-image OpImageRead with Bias (without Lod) must fail.
    {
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
        let img_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba8, None);
        let ptr_img = b.type_pointer(None, StorageClass::UniformConstant, img_ty);
        let img_var = b.variable(ptr_img, None, StorageClass::UniformConstant, None);
        b.decorate(img_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(img_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
        let c0 = b.constant_bit32(i32_ty, 0);
        let f0 = b.constant_bit32(f32_ty, 0);
        let coord = b.constant_composite(ivec2, vec![c0, c0]);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let img = b.load(img_ty, None, img_var, None, vec![]).unwrap();
        let _tex = b.image_read(vec4, None, img, coord, Some(ImageOperands::BIAS), vec![Operand::IdRef(f0)]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, main, "main", vec![img_var]);
        b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);
        let err = translate(&assemble_bytes(b)).expect_err("storage OpImageRead with Bias must fail");
        assert!(matches!(err, FrontendError::Unsupported(_)), "got {err:?}");
    }

    // 6. Disallowed image ops on SubpassData / SubpassDataMs in Fragment must fail:
    // OpImageFetch, OpImageQuerySize, OpImageQuerySizeLod, OpImageTexelPointer, OpImageWrite.
    for ms in [0u32, 1u32] {
        for kind in ["fetch", "query_size", "query_size_lod", "texel_ptr", "write"] {
            let mut b = rspirv::dr::Builder::new();
            b.set_version(1, 3);
            b.capability(Capability::Shader);
            b.capability(Capability::InputAttachment);
            b.capability(Capability::ImageQuery);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let i32_ty = b.type_int(32, 1);
            let u32_ty = b.type_int(32, 0);
            let f32_ty = b.type_float(32, None);
            let ivec2 = b.type_vector(i32_ty, 2);
            let uvec2 = b.type_vector(u32_ty, 2);
            let vec4 = b.type_vector(f32_ty, 4);
            let void_fn = b.type_function(void, vec![]);
            let subpass_ty = b.type_image(f32_ty, Dim::DimSubpassData, 0, 0, ms, 2, ImageFormat::Unknown, None);
            let ptr_subpass = b.type_pointer(None, StorageClass::UniformConstant, subpass_ty);
            let ptr_texel = b.type_pointer(None, StorageClass::Image, f32_ty);
            let sub_var = b.variable(ptr_subpass, None, StorageClass::UniformConstant, None);
            b.decorate(sub_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
            b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
            b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(0)]);
            let c0 = b.constant_bit32(i32_ty, 0);
            let off = b.constant_composite(ivec2, vec![c0, c0]);
            let f0 = b.constant_bit32(f32_ty, 0);
            let tex0 = b.constant_composite(vec4, vec![f0, f0, f0, f0]);
            let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
            b.begin_block(None).unwrap();
            match kind {
                "fetch" => {
                    let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
                    let _ = b.image_fetch(vec4, None, img, off, None, vec![]).unwrap();
                }
                "query_size" => {
                    let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
                    let _ = b.image_query_size(uvec2, None, img).unwrap();
                }
                "query_size_lod" => {
                    let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
                    let _ = b.image_query_size_lod(uvec2, None, img, c0).unwrap();
                }
                "texel_ptr" => {
                    let _ = b.image_texel_pointer(ptr_texel, None, sub_var, off, c0).unwrap();
                }
                "write" => {
                    let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
                    b.image_write(img, off, tex0, None, vec![]).unwrap();
                }
                _ => unreachable!(),
            }
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::Fragment, main, "main", vec![sub_var]);
            let err = translate(&assemble_bytes(b))
                .expect_err(&format!("ms={ms} kind={kind} on SubpassData must fail"));
            assert!(matches!(err, FrontendError::Unsupported(_)), "ms={ms} kind={kind} got {err:?}");
        }
    }
}
