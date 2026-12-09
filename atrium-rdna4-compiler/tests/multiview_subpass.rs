//! RDNA4 compiler tests for Multiview (`Builtin::ViewIndex`) and Subpass Input Attachments
//! (`ImageDim::SubpassData`).

use atrium_gir::*;
use atrium_rdna4_compiler::{compile, listing, ps_input, Abi, Error};
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionModel, FunctionControl,
    ImageFormat, MemoryModel, StorageClass,
};

fn assemble_bytes(b: rspirv::dr::Builder) -> Vec<u8> {
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn empty_fn(name: &str, stage: Stage) -> Function {
    Function {
        name: name.into(),
        stage,
        inputs: vec![],
        outputs: vec![],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    }
}

#[test]
fn rdna4_view_index_vs_and_fs_abi_and_isel() {
    // 1. Vertex shader with DrawIndex + ViewIndex + Position output + 1 varying.
    let mut vs = empty_fn("vs_mv", Stage::Vertex);
    vs.buffers = vec![(0, 0)];
    vs.outputs = vec![
        Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) },
        Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) },
    ];
    let vi = vs.new_value(Ty::I32);
    let di = vs.new_value(Ty::I32);
    let sum = vs.new_value(Ty::I32);
    let sum_f = vs.new_value(Ty::F32);
    let f1 = vs.new_value(Ty::F32);
    let pos = vs.new_value(Ty::V(Scalar::F32, 4));
    vs.body = vec![
        Node::Inst(Inst { result: Some(vi), op: Op::Builtin(Builtin::ViewIndex) }),
        Node::Inst(Inst { result: Some(di), op: Op::Builtin(Builtin::DrawIndex) }),
        Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::IAdd, vi, di) }),
        Node::Inst(Inst { result: Some(sum_f), op: Op::Conv(ConvOp::SToF, sum) }),
        Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![sum_f, f1, f1, f1]) }),
        Node::Inst(Inst { result: None, op: Op::Export(vec![pos, pos]) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let bin = compile(&vs).expect("VS with ViewIndex + DrawIndex must compile");
    assert!(bin.abi.view_index);
    assert!(bin.abi.draw_index);
    assert_eq!(bin.abi.attr_ring_sgprs(), 4);
    assert_eq!(bin.abi.base_vertex_sgpr(), 12);
    assert_eq!(bin.abi.draw_index_sgpr(), Some(14));
    assert_eq!(bin.abi.view_index_sgpr(), Some(15));
    assert_eq!(bin.abi.fixed_user(), 8);
    assert_eq!(bin.abi.buffer_sgpr(0), 16);
    assert_eq!(bin.abi.user_sgprs(), 10);
    let text = listing(&bin.code);
    assert!(text.contains("V_MOV_B32") && text.contains("(\"SRC0\", 15)"), "VS must read ViewIndex from s15:\n{text}");

    // 2. Fragment shader with ViewIndex + 1 buffer + push constants.
    let mut fs = empty_fn("fs_mv", Stage::Fragment);
    fs.buffers = vec![(0, 0)];
    fs.push_bytes = 16;
    fs.outputs = vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) }];
    let vi = fs.new_value(Ty::I32);
    let vi_f = fs.new_value(Ty::F32);
    let z = fs.new_value(Ty::I32);
    let buf_v = fs.new_value(Ty::F32);
    let f1 = fs.new_value(Ty::F32);
    let col = fs.new_value(Ty::V(Scalar::F32, 4));
    fs.body = vec![
        Node::Inst(Inst { result: Some(vi), op: Op::Builtin(Builtin::ViewIndex) }),
        Node::Inst(Inst { result: Some(vi_f), op: Op::Conv(ConvOp::SToF, vi) }),
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(buf_v), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, z) }),
        Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(col), op: Op::Construct(vec![vi_f, buf_v, f1, f1]) }),
        Node::Inst(Inst { result: None, op: Op::Export(vec![col]) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let fbin = compile(&fs).expect("FS with ViewIndex must compile");
    assert!(fbin.abi.view_index);
    assert_eq!(fbin.abi.user_base(), 0);
    assert_eq!(fbin.abi.fixed_user(), 1);
    assert_eq!(fbin.abi.view_index_sgpr(), Some(0));
    assert_eq!(fbin.abi.buffer_sgpr(0), 1);
    assert_eq!(fbin.abi.push_sgpr(), Some(3));
    assert_eq!(fbin.abi.user_sgprs(), 5);
    let ftext = listing(&fbin.code);
    assert!(ftext.contains("V_MOV_B32") && ftext.contains("(\"SRC0\", 0)"), "FS must read ViewIndex from s0:\n{ftext}");
}

#[test]
fn rdna4_view_index_promotes_to_descriptor_table_when_user_sgprs_exceed_16() {
    // VS: fixed_user = 4 (attr ring) + 2 (base v/i) + 1 (draw_index) + 1 (view_index) = 8.
    // 5 buffers = 10 inline SGPRs -> 18 > 16 -> promotes to descriptor table (8 + 2 = 10 <= 16).
    let mut vs = empty_fn("vs_promote", Stage::Vertex);
    vs.buffers = (0..5).map(|b| (0, b)).collect();
    vs.outputs = vec![
        Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) },
        Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) },
    ];
    let vi = vs.new_value(Ty::I32);
    let di = vs.new_value(Ty::I32);
    let z = vs.new_value(Ty::I32);
    let b4 = vs.new_value(Ty::F32);
    let sum = vs.new_value(Ty::I32);
    let sum_f = vs.new_value(Ty::F32);
    let pos = vs.new_value(Ty::V(Scalar::F32, 4));
    vs.body = vec![
        Node::Inst(Inst { result: Some(vi), op: Op::Builtin(Builtin::ViewIndex) }),
        Node::Inst(Inst { result: Some(di), op: Op::Builtin(Builtin::DrawIndex) }),
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(b4), op: Op::Load(Space::Buffer { set: 0, binding: 4 }, z) }),
        Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::IAdd, vi, di) }),
        Node::Inst(Inst { result: Some(sum_f), op: Op::Conv(ConvOp::SToF, sum) }),
        Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![sum_f, b4, b4, b4]) }),
        Node::Inst(Inst { result: None, op: Op::Export(vec![pos, pos]) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    let abi = Abi::for_function(&vs);
    assert!(abi.descriptor_table, "VS with 8 fixed + 10 buffer SGPRs must promote");
    assert_eq!(abi.desc_table_sgpr(), Some(16));
    assert_eq!(abi.user_sgprs_usize(), 10);
    compile(&vs).expect("promoted VS with ViewIndex must compile");

    // FS: fixed_user = 1 (view_index). 8 buffers = 16 inline SGPRs -> 17 > 16 -> promotes (1 + 2 = 3 <= 16).
    let mut fs = empty_fn("fs_promote", Stage::Fragment);
    fs.buffers = (0..8).map(|b| (0, b)).collect();
    fs.outputs = vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) }];
    let vi = fs.new_value(Ty::I32);
    let vi_f = fs.new_value(Ty::F32);
    let z = fs.new_value(Ty::I32);
    let b7 = fs.new_value(Ty::F32);
    let col = fs.new_value(Ty::V(Scalar::F32, 4));
    fs.body = vec![
        Node::Inst(Inst { result: Some(vi), op: Op::Builtin(Builtin::ViewIndex) }),
        Node::Inst(Inst { result: Some(vi_f), op: Op::Conv(ConvOp::SToF, vi) }),
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(b7), op: Op::Load(Space::Buffer { set: 0, binding: 7 }, z) }),
        Node::Inst(Inst { result: Some(col), op: Op::Construct(vec![vi_f, b7, b7, b7]) }),
        Node::Inst(Inst { result: None, op: Op::Export(vec![col]) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    let fabi = Abi::for_function(&fs);
    assert!(fabi.descriptor_table, "FS with 1 fixed + 16 buffer SGPRs must promote");
    assert_eq!(fabi.desc_table_sgpr(), Some(1));
    assert_eq!(fabi.user_sgprs_usize(), 3);
    compile(&fs).expect("promoted FS with ViewIndex must compile");
}

#[test]
fn rdna4_subpass_data_end_to_end_ps_input_ena_and_image_load() {
    // End-to-end SPIR-V -> GIR -> RDNA4 for Fragment shader reading Dim::SubpassData
    // with relative offset ivec2(1, -1) and NO explicit BuiltIn::FragCoord.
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

    let c1 = b.constant_bit32(i32_ty, 1);
    let cm1 = b.constant_bit32(i32_ty, (-1i32) as u32);
    let off = b.constant_composite(ivec2, vec![c1, cm1]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
    let tex = b.image_read(vec4, None, img, off, None, vec![]).unwrap();
    b.store(col_var, tex, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![sub_var, col_var]);

    let spv = atrium_spv_frontend::translate(&assemble_bytes(b)).unwrap();
    let gir = atrium_gir::build::build(&spv, 0).unwrap();
    let bin = compile(&gir).expect("SubpassData FS must compile to RDNA4");

    assert_ne!(
        bin.ps_input_ena & (ps_input::POS_X_FLOAT | ps_input::POS_Y_FLOAT),
        0,
        "POS_X_FLOAT|POS_Y_FLOAT must be set even without explicit FragCoord"
    );
    assert_eq!(
        bin.ps_input_ena & (ps_input::POS_X_FLOAT | ps_input::POS_Y_FLOAT),
        ps_input::POS_X_FLOAT | ps_input::POS_Y_FLOAT
    );
    assert!(bin.abi.descriptor_table);
    assert_eq!(bin.abi.images, vec![(0, 2)]);

    let text = listing(&bin.code);
    assert!(text.contains("V_FLOOR_F32"), "expected V_FLOOR_F32:\n{text}");
    assert!(text.contains("V_CVT_I32_F32"), "expected V_CVT_I32_F32:\n{text}");
    assert!(text.contains("V_ADD_NC_U32"), "expected V_ADD_NC_U32:\n{text}");
    assert!(text.contains("IMAGE_LOAD"), "expected IMAGE_LOAD:\n{text}");
}

#[test]
fn rdna4_subpass_data_rejects_non_fragment_stage() {
    let mut cs = empty_fn("cs_subpass", Stage::Compute);
    let z = cs.new_value(Ty::I32);
    let c = cs.new_value(Ty::V(Scalar::I32, 2));
    let out = cs.new_value(Ty::V(Scalar::F32, 4));
    cs.body = vec![
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c), op: Op::Construct(vec![z, z]) }),
        Node::Inst(Inst {
            result: Some(out),
            op: Op::ImageLoad {
                image: (0, 0),
                coord: c,
                lod: None,
                sample: None,
                dim: ImageDim::SubpassData,
            },
        }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    let err = compile(&cs).expect_err("SubpassData in Compute must fail");
    assert!(matches!(err, Error::Internal(_) | Error::Unsupported(_)), "got {err:?}");
}

#[test]
fn rdna4_view_index_with_subpass_data_fragment_shader() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::MultiView);
    b.capability(Capability::InputAttachment);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let ivec2 = b.type_vector(i32_ty, 2);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32_ty);
    let vi_var = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(vi_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::ViewIndex)]);

    let subpass_ty = b.type_image(f32_ty, Dim::DimSubpassData, 0, 0, 0, 2, ImageFormat::Unknown, None);
    let ptr_subpass = b.type_pointer(None, StorageClass::UniformConstant, subpass_ty);
    let sub_var = b.variable(ptr_subpass, None, StorageClass::UniformConstant, None);
    b.decorate(sub_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(0)]);

    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, vec4);
    let col_var = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(col_var, Decoration::Location, vec![Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(i32_ty, 0);
    let off = b.constant_composite(ivec2, vec![c0, c0]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let vi = b.load(i32_ty, None, vi_var, None, vec![]).unwrap();
    let vif = b.convert_s_to_f(f32_ty, None, vi).unwrap();
    let img = b.load(subpass_ty, None, sub_var, None, vec![]).unwrap();
    let tex = b.image_read(vec4, None, img, off, None, vec![]).unwrap();
    let r = b.composite_extract(f32_ty, None, tex, vec![0]).unwrap();
    let sum = b.f_add(f32_ty, None, r, vif).unwrap();
    let out = b.composite_insert(vec4, None, sum, tex, vec![0]).unwrap();
    b.store(col_var, out, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![vi_var, sub_var, col_var]);

    let spv = atrium_spv_frontend::translate(&assemble_bytes(b)).unwrap();
    let gir = atrium_gir::build::build(&spv, 0).unwrap();
    let bin = compile(&gir).expect("FS ViewIndex + SubpassData must compile");
    assert!(bin.abi.view_index);
    assert_eq!(bin.abi.view_index_sgpr(), Some(0));
    assert_eq!(bin.abi.desc_table_sgpr(), Some(1));
    assert_eq!(
        bin.ps_input_ena & (ps_input::POS_X_FLOAT | ps_input::POS_Y_FLOAT),
        ps_input::POS_X_FLOAT | ps_input::POS_Y_FLOAT
    );
}

#[test]
fn rdna4_subpass_data_ms_end_to_end_and_sample_mismatch_rejected() {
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
    b.decorate(sub_var, Decoration::Binding, vec![Operand::LiteralBit32(1)]);
    b.decorate(sub_var, Decoration::InputAttachmentIndex, vec![Operand::LiteralBit32(0)]);

    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, vec4);
    let col_var = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(col_var, Decoration::Location, vec![Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(i32_ty, 0);
    let c2 = b.constant_bit32(i32_ty, 2);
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
            Some(rspirv::spirv::ImageOperands::SAMPLE),
            vec![Operand::IdRef(c2)],
        )
        .unwrap();
    b.store(col_var, tex, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![sub_var, col_var]);

    let spv = atrium_spv_frontend::translate(&assemble_bytes(b)).unwrap();
    let gir = atrium_gir::build::build(&spv, 0).unwrap();
    let bin = compile(&gir).expect("SubpassDataMs FS must compile to RDNA4");
    assert_eq!(
        bin.ps_input_ena & (ps_input::POS_X_FLOAT | ps_input::POS_Y_FLOAT),
        ps_input::POS_X_FLOAT | ps_input::POS_Y_FLOAT
    );
    let text = listing(&bin.code);
    assert!(text.contains("IMAGE_LOAD"), "expected IMAGE_LOAD:\n{text}");

    // Mismatched sample presence on SubpassData vs SubpassDataMs must fail in RDNA4 compile.
    for (dim, has_sample) in [(ImageDim::SubpassData, true), (ImageDim::SubpassDataMs, false)] {
        let mut fs = empty_fn("fs_bad", Stage::Fragment);
        let z = fs.new_value(Ty::I32);
        let c = fs.new_value(Ty::V(Scalar::I32, 2));
        let out = fs.new_value(Ty::V(Scalar::F32, 4));
        fs.body = vec![
            Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(c), op: Op::Construct(vec![z, z]) }),
            Node::Inst(Inst {
                result: Some(out),
                op: Op::ImageLoad {
                    image: (0, 0),
                    coord: c,
                    lod: None,
                    sample: has_sample.then_some(z),
                    dim,
                },
            }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        assert!(compile(&fs).is_err());
    }
}
