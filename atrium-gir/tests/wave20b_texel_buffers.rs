//! Wave 20B: GIR build + verify tests for texel buffers (`SampledBuffer` / `ImageBuffer`)
//! scalar and descriptor array accesses.

use std::collections::HashMap;

use atrium_gir::build::build;
use atrium_gir::passes::optimize;
use atrium_gir::verify::verify;
use atrium_gir::*;
use atrium_spv_ir as s;

#[test]
fn gir_lowers_and_verifies_scalar_and_indexed_texel_buffers_without_samplers() {
    let f32_v4 = s::Type::Vec4(s::VecElement::F32);
    let img_buf_ty = s::Type::Image(s::ImageDimensionality::Buffer);
    let sampled_buf_ty = s::Type::SampledImage(s::ImageDimensionality::Buffer);

    let v_idx = s::Value { id: s::ValueId(1), ty: s::Type::I32 };
    let v_c0 = s::Value { id: s::ValueId(2), ty: s::Type::I32 };
    let v_sc_img = s::Value { id: s::ValueId(3), ty: sampled_buf_ty };
    let v_sz = s::Value { id: s::ValueId(4), ty: s::Type::I32 };
    let v_t0 = s::Value { id: s::ValueId(5), ty: f32_v4.clone() };
    let v_arr_u = s::Value { id: s::ValueId(6), ty: img_buf_ty.clone() };
    let v_t1 = s::Value { id: s::ValueId(7), ty: f32_v4.clone() };
    let v_sum = s::Value { id: s::ValueId(8), ty: f32_v4 };
    let v_arr_s = s::Value { id: s::ValueId(9), ty: img_buf_ty };
    let v_gid = s::Value { id: s::ValueId(10), ty: s::Type::Vec3(s::VecElement::I32) };

    let mut blocks = HashMap::new();
    blocks.insert(
        s::BlockId(0),
        s::Block {
            id: s::BlockId(0),
            kind: s::BlockKind::Linear,
            insts: vec![
                s::Inst {
                    op: s::Op::LoadBuiltin(s::BuiltinKind::GlobalInvocationId),
                    result: Some(v_gid.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::VectorExtract { vector: v_gid, index: 0 },
                    result: Some(v_idx.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::ConstInt { value: 0, kind: s::IntKind::I32 },
                    result: Some(v_c0.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::ImageHandle { set: 0, binding: 0 },
                    result: Some(v_sc_img.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::ImageQuerySize(v_sc_img.clone()),
                    result: Some(v_sz.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::ImageFetch { image: v_sc_img, coord: v_sz, lod: None, sample: None },
                    result: Some(v_t0.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::ImageHandleIndexed {
                        set: 0,
                        binding: 1,
                        array_index: v_idx.clone(),
                        non_uniform: true,
                    },
                    result: Some(v_arr_u.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::ImageFetch {
                        image: v_arr_u,
                        coord: v_c0.clone(),
                        lod: None,
                        sample: None,
                    },
                    result: Some(v_t1.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::FAdd(v_t0, v_t1),
                    result: Some(v_sum.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::ImageHandleIndexed {
                        set: 0,
                        binding: 2,
                        array_index: v_idx,
                        non_uniform: true,
                    },
                    result: Some(v_arr_s.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::ImageWrite { image: v_arr_s, coord: v_c0, texel: v_sum },
                    result: None,
                    source_spirv_offset: 0,
                },
                s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
            ],
        },
    );

    let spv_mod = s::Module {
        functions: vec![s::Function {
            name: "main".into(),
            stage: s::ShaderStage::Compute,
            params: vec![],
            return_type: s::Type::Void,
            entry_block: s::BlockId(0),
            blocks,
            local_size: Some((32, 1, 1)),
            ssbo_bindings: HashMap::new(),
            ubo_bindings: HashMap::new(),
            workgroup_size: 0,
            scratch_bytes: 0,
            workgroup_var_offset: HashMap::new(),
            output_varying_byte_offset: HashMap::new(),
            input_varying_byte_offset: HashMap::new(),
            frag_depth_output: None,
            sample_mask_output: None,
            varying_output_bytes: 0,
            descriptor_arrays: vec![
                s::DescriptorArrayBinding {
                    set: 0,
                    binding: 1,
                    kind: s::DescriptorArrayKind::SampledImage,
                    array_len: None,
                },
                s::DescriptorArrayBinding {
                    set: 0,
                    binding: 2,
                    kind: s::DescriptorArrayKind::StorageImage,
                    array_len: None,
                },
            ],
        }],
        entry_points: vec![s::EntryPoint {
            name: "main".into(),
            stage: s::ShaderStage::Compute,
            function_index: 0,
        }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![],
    };

    let mut gir = build(&spv_mod, 0).expect("gir build");
    optimize(&mut gir);
    verify(&gir).expect("gir verify");

    assert!(gir.samplers().is_empty(), "texel buffers must not allocate samplers: {:?}", gir.samplers());
    assert_eq!(gir.images(), vec![(0, 0)]);
    assert_eq!(gir.descriptor_arrays.len(), 2);
    assert_eq!(gir.descriptor_arrays[0].kind, DescriptorArrayKind::SampledImage);
    assert_eq!(gir.descriptor_arrays[1].kind, DescriptorArrayKind::StorageImage);

    assert!(gir.body.iter().any(|n| matches!(
        n,
        Node::Inst(i) if matches!(i.op, Op::ImageQuerySize { image: (0, 0), lod: None })
    )));
    assert!(gir.body.iter().any(|n| matches!(
        n,
        Node::Inst(i) if matches!(i.op, Op::ImageLoad { dim: ImageDim::Dim1D, .. })
    )));
    assert!(gir.body.iter().any(|n| matches!(
        n,
        Node::Inst(i) if matches!(i.op, Op::ImageLoadIndexed { non_uniform: true, .. })
    )));
    assert!(gir.body.iter().any(|n| matches!(
        n,
        Node::Inst(i) if matches!(i.op, Op::ImageStoreIndexed { non_uniform: true, .. })
    )));
}
