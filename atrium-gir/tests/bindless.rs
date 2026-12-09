//! Integration tests for GIR descriptor indexing, `DrawIndex`, verifier, uniformity, and interpreter.

use std::collections::HashMap;

use atrium_gir::build::build;
use atrium_gir::interp::{
    run_graphics_with_resources, run_with_resources, ImageData, Invocation, Resources, SamplerData,
};
use atrium_gir::passes::{optimize, uniformity};
use atrium_gir::verify::verify;
use atrium_gir::*;
use atrium_spv_ir as s;

#[test]
fn draw_index_builds_verifies_is_uniform_and_interprets() {
    let di = s::Value { id: s::ValueId(1), ty: s::Type::I32 };
    let z = s::Value { id: s::ValueId(2), ty: s::Type::F32 };
    let one = s::Value { id: s::ValueId(3), ty: s::Type::F32 };
    let pos = s::Value { id: s::ValueId(4), ty: s::Type::Vec4(s::VecElement::F32) };
    let out_p = s::Value {
        id: s::ValueId(5),
        ty: s::Type::Pointer(s::StorageClass::Output, Box::new(s::Type::I32)),
    };
    let pos_p = s::Value {
        id: s::ValueId(6),
        ty: s::Type::Pointer(s::StorageClass::Output, Box::new(s::Type::Vec4(s::VecElement::F32))),
    };

    let mut blocks = HashMap::new();
    blocks.insert(
        s::BlockId(0),
        s::Block {
            id: s::BlockId(0),
            kind: s::BlockKind::Linear,
            insts: vec![
                s::Inst { op: s::Op::LoadBuiltin(s::BuiltinKind::DrawIndex), result: Some(di.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::ConstFloat { value: 0.0, kind: s::FloatKind::F32 }, result: Some(z.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::ConstFloat { value: 1.0, kind: s::FloatKind::F32 }, result: Some(one.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::ConstVec(vec![z.clone(), z.clone(), z.clone(), one]), result: Some(pos.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::Store { ptr: out_p, value: di }, result: None, source_spirv_offset: 0 },
                s::Inst { op: s::Op::Store { ptr: pos_p, value: pos }, result: None, source_spirv_offset: 0 },
                s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
            ],
        },
    );

    let mut output_varying_byte_offset = HashMap::new();
    output_varying_byte_offset.insert(s::ValueId(5), 0u32);
    let spv_mod = s::Module {
        functions: vec![s::Function {
            name: "main".into(),
            stage: s::ShaderStage::Vertex,
            params: vec![],
            return_type: s::Type::Void,
            entry_block: s::BlockId(0),
            blocks,
            local_size: None,
            ssbo_bindings: HashMap::new(),
            ubo_bindings: HashMap::new(),
            workgroup_size: 0,
            scratch_bytes: 0,
            workgroup_var_offset: HashMap::new(),
            output_varying_byte_offset,
            input_varying_byte_offset: HashMap::new(),
            frag_depth_output: None,
            sample_mask_output: None,
            varying_output_bytes: 4,
            descriptor_arrays: vec![],
        }],
        entry_points: vec![s::EntryPoint { name: "main".into(), stage: s::ShaderStage::Vertex, function_index: 0 }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![s::Varying {
            location: 0,
            offset: 0,
            ty: s::Type::I32,
        }],
    };

    let mut gir = build(&spv_mod, 0).unwrap();
    verify(&gir).unwrap();
    optimize(&mut gir);
    verify(&gir).unwrap();

    let u = uniformity::analyse(&gir);
    let di_vid = gir
        .body
        .iter()
        .find_map(|n| match n {
            Node::Inst(Inst { result: Some(v), op: Op::Builtin(Builtin::DrawIndex) }) => Some(*v),
            _ => None,
        })
        .expect("expected Builtin::DrawIndex");
    assert!(u.is_uniform(di_vid), "DrawIndex must be uniform");

    let mut res = Resources::default();
    let invs = vec![Invocation {
        draw_index: 7,
        ..Default::default()
    }];
    let exports = run_graphics_with_resources(&gir, &invs, &mut res).unwrap();
    assert!(exports[0].contains(&7), "expected draw_index 7 in exports {:?}", exports[0]);
}

#[test]
fn indexed_ssbo_and_images_build_verify_uniformity_and_interp() {
    let lid3 = s::Value { id: s::ValueId(1), ty: s::Type::Vec3(s::VecElement::U32) };
    let idx = s::Value { id: s::ValueId(2), ty: s::Type::U32 };
    let c0 = s::Value { id: s::ValueId(3), ty: s::Type::U32 };
    let c1 = s::Value { id: s::ValueId(4), ty: s::Type::U32 };
    let c4 = s::Value { id: s::ValueId(5), ty: s::Type::U32 };
    let off_dyn = s::Value { id: s::ValueId(6), ty: s::Type::U32 };
    let loaded = s::Value { id: s::ValueId(7), ty: s::Type::U32 };
    let half = s::Value { id: s::ValueId(8), ty: s::Type::F32 };
    let uv = s::Value { id: s::ValueId(9), ty: s::Type::Vec2(s::VecElement::F32) };
    let lod0 = s::Value { id: s::ValueId(10), ty: s::Type::F32 };
    let si = s::Value {
        id: s::ValueId(11),
        ty: s::Type::SampledImage(s::ImageDimensionality::Dim2D),
    };
    let texel = s::Value { id: s::ValueId(12), ty: s::Type::Vec4(s::VecElement::F32) };
    let i0 = s::Value { id: s::ValueId(13), ty: s::Type::I32 };
    let icoord = s::Value { id: s::ValueId(14), ty: s::Type::Vec2(s::VecElement::I32) };
    let img = s::Value {
        id: s::ValueId(15),
        ty: s::Type::Image(s::ImageDimensionality::Dim2D),
    };
    let sz = s::Value { id: s::ValueId(16), ty: s::Type::Vec2(s::VecElement::I32) };

    let mut blocks = HashMap::new();
    blocks.insert(
        s::BlockId(0),
        s::Block {
            id: s::BlockId(0),
            kind: s::BlockKind::Linear,
            insts: vec![
                s::Inst { op: s::Op::LoadBuiltin(s::BuiltinKind::LocalInvocationId), result: Some(lid3.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::VectorExtract { vector: lid3, index: 0 }, result: Some(idx.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::ConstInt { value: 0, kind: s::IntKind::U32 }, result: Some(c0.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::ConstInt { value: 1, kind: s::IntKind::U32 }, result: Some(c1.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::ConstInt { value: 4, kind: s::IntKind::U32 }, result: Some(c4.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::IMul(idx.clone(), c4), result: Some(off_dyn.clone()), source_spirv_offset: 0 },
                s::Inst {
                    op: s::Op::LoadIndexed { set: 0, binding: 0, array_index: idx.clone(), non_uniform: true, offset: c0.clone() },
                    result: Some(loaded.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::StoreIndexed { set: 0, binding: 0, array_index: c1.clone(), non_uniform: false, offset: off_dyn, value: loaded },
                    result: None,
                    source_spirv_offset: 0,
                },
                s::Inst { op: s::Op::ConstFloat { value: 0.5, kind: s::FloatKind::F32 }, result: Some(half.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::ConstVec(vec![half.clone(), half]), result: Some(uv.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::ConstFloat { value: 0.0, kind: s::FloatKind::F32 }, result: Some(lod0.clone()), source_spirv_offset: 0 },
                s::Inst {
                    op: s::Op::ImageHandleIndexed { set: 0, binding: 1, array_index: idx.clone(), non_uniform: true },
                    result: Some(si.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst {
                    op: s::Op::ImageSampleExplicitLod { sampled_image: si, coord: uv, lod: lod0 },
                    result: Some(texel.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst { op: s::Op::ConstInt { value: 0, kind: s::IntKind::I32 }, result: Some(i0.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::ConstVec(vec![i0.clone(), i0]), result: Some(icoord.clone()), source_spirv_offset: 0 },
                s::Inst {
                    op: s::Op::ImageHandleIndexed { set: 0, binding: 2, array_index: c0, non_uniform: false },
                    result: Some(img.clone()),
                    source_spirv_offset: 0,
                },
                s::Inst { op: s::Op::ImageQuerySize(img.clone()), result: Some(sz.clone()), source_spirv_offset: 0 },
                s::Inst { op: s::Op::ImageWrite { image: img, coord: icoord, texel }, result: None, source_spirv_offset: 0 },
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
            local_size: Some((3, 1, 1)),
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
                s::DescriptorArrayBinding { set: 0, binding: 0, kind: s::DescriptorArrayKind::Buffer, array_len: None },
                s::DescriptorArrayBinding { set: 0, binding: 1, kind: s::DescriptorArrayKind::CombinedImageSampler, array_len: None },
                s::DescriptorArrayBinding { set: 0, binding: 2, kind: s::DescriptorArrayKind::StorageImage, array_len: Some(2) },
            ],
        }],
        entry_points: vec![s::EntryPoint { name: "main".into(), stage: s::ShaderStage::Compute, function_index: 0 }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![],
    };

    let mut gir = build(&spv_mod, 0).unwrap();
    verify(&gir).unwrap();
    optimize(&mut gir);
    verify(&gir).unwrap();

    let u = uniformity::analyse(&gir);
    for node in &gir.body {
        if let Node::Inst(Inst {
            result: Some(v),
            op: Op::LoadIndexed { non_uniform: true, .. } | Op::ImageSampleIndexed { .. },
        }) = node
        {
            assert!(!u.is_uniform(*v), "indexed non-uniform load/sample must be divergent");
        }
    }

    let mut res = Resources::default();
    res.buffer_arrays.insert(
        (0, 0),
        vec![
            11u32.to_le_bytes().to_vec(),
            vec![0u8; 16], // 4 slots; lane 2 reads OOB idx=2 -> 0 and writes slot 2!
        ],
    );
    res.combined_image_arrays.insert(
        (0, 1),
        vec![
            (
                ImageData::new_2d(1, 1, vec![[0.25, 0.5, 0.75, 1.0]]),
                SamplerData::default(),
            ),
            (
                ImageData::new_2d(1, 1, vec![[0.1, 0.2, 0.3, 1.0]]),
                SamplerData::default(),
            ),
        ],
    );
    res.image_arrays
        .insert((0, 2), vec![ImageData::new_2d(1, 1, vec![[0.0; 4]])]);

    run_with_resources(&gir, [1, 1, 1], &mut res).unwrap();

    let out = &res.buffer_arrays[&(0, 0)][1];
    assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), 11);
    assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), 0);
    // Lane 2 OOB sample wrote [0, 0, 0, 0]; lane 0/1 wrote sampled color before lane 2 overwrote (last lane wins at (0,0) = 0)
    assert_eq!(res.image_arrays[&(0, 2)][0].texels[0], [0.0; 4]);
}

#[test]
fn verify_rejects_bad_indexed_descriptor_types_and_missing_decl() {
    let mut f = Function {
        name: "bad_idx".into(),
        stage: Stage::Compute,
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
    };
    let z = f.new_value(Ty::I32);
    let r = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst {
        result: Some(r),
        op: Op::LoadIndexed {
            set: 0,
            binding: 0,
            array_index: z,
            non_uniform: false,
            offset: z,
        },
    }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    assert!(verify(&f).is_err(), "undeclared descriptor array must fail verify");

    f.descriptor_arrays.push(DescriptorArrayDecl {
        set: 0,
        binding: 0,
        kind: DescriptorArrayKind::StorageImage,
        max_count: Some(4),
    });
    assert!(verify(&f).is_err(), "mismatched DescriptorArrayKind must fail verify");

    f.descriptor_arrays[0].kind = DescriptorArrayKind::Buffer;
    let fz = f.new_value(Ty::F32);
    f.body.insert(1, Node::Inst(Inst { result: Some(fz), op: Op::Const(0) }));
    if let Node::Inst(Inst {
        op: Op::LoadIndexed { array_index, .. },
        ..
    }) = &mut f.body[2]
    {
        *array_index = fz;
    }
    assert!(verify(&f).is_err(), "non-I32 array_index must fail verify");
}
