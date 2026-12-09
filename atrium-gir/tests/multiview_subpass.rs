//! GIR build, verify, uniformity, and interpreter tests for Multiview (`Builtin::ViewIndex`)
//! and Subpass Input Attachments (`ImageDim::SubpassData`).

use atrium_gir::interp::{run_graphics_with_resources, ImageData, Invocation, Resources};
use atrium_gir::passes::uniformity;
use atrium_gir::{build, verify, Builtin, ImageDim, Inst, Node, Op, Output, OutputKind, Scalar, Stage, Ty};
use atrium_spv_ir as s;
use std::collections::HashMap;

fn spv_graphics_module(
    stage: s::ShaderStage,
    insts: Vec<s::Inst>,
    outputs: HashMap<s::ValueId, u32>,
    uniforms: Vec<s::UniformBinding>,
) -> s::Module {
    let eb = s::BlockId(0);
    let has_out = !outputs.is_empty();
    let mut blocks = HashMap::new();
    blocks.insert(eb, s::Block { id: eb, kind: s::BlockKind::Linear, insts });
    s::Module {
        functions: vec![s::Function {
            name: "main".into(),
            stage,
            params: vec![],
            return_type: s::Type::Void,
            entry_block: eb,
            blocks,
            local_size: None,
            ssbo_bindings: HashMap::new(),
            workgroup_size: 0,
            workgroup_var_offset: HashMap::new(),
            output_varying_byte_offset: outputs,
            input_varying_byte_offset: HashMap::new(),
            frag_depth_output: None,
            sample_mask_output: None,
            ubo_bindings: HashMap::new(),
            varying_output_bytes: if has_out { 16 } else { 0 },
            scratch_bytes: 0,
            descriptor_arrays: vec![],
        }],
        entry_points: vec![s::EntryPoint { stage, function_index: 0, name: "main".into() }],
        uniforms,
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: if has_out {
            vec![s::Varying {
                location: 0,
                offset: 0,
                ty: s::Type::Vec4(s::VecElement::F32),
            }]
        } else {
            vec![]
        },
    }
}

#[test]
fn gir_view_index_vs_and_fs_build_verify_uniformity_and_interp() {
    for stage in [s::ShaderStage::Vertex, s::ShaderStage::Fragment] {
        let vi = s::Value { id: s::ValueId(1), ty: s::Type::I32 };
        let c0 = s::Value { id: s::ValueId(2), ty: s::Type::F32 };
        let f_vi = s::Value { id: s::ValueId(3), ty: s::Type::F32 };
        let out_v = s::Value { id: s::ValueId(4), ty: s::Type::Vec4(s::VecElement::F32) };
        let out_ptr = s::Value {
            id: s::ValueId(5),
            ty: s::Type::Pointer(s::StorageClass::Output, Box::new(out_v.ty.clone())),
        };
        let insts = vec![
            s::Inst { op: s::Op::LoadBuiltin(s::BuiltinKind::ViewIndex), result: Some(vi.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstFloat { value: 0.0, kind: s::FloatKind::F32 }, result: Some(c0.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::Bitcast(vi.clone(), s::Type::F32), result: Some(f_vi.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstVec(vec![f_vi.clone(), c0.clone(), c0.clone(), c0.clone()]), result: Some(out_v.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::Store { ptr: out_ptr.clone(), value: out_v }, result: None, source_spirv_offset: 0 },
            s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
        ];
        let mut outs = HashMap::new();
        outs.insert(out_ptr.id, 0);
        let m = spv_graphics_module(stage, insts, outs, vec![]);
        let gir = build::build(&m, 0).expect("ViewIndex build must succeed");
        verify::verify(&gir).expect("ViewIndex GIR must verify");
        let u = uniformity::analyse(&gir);
        let vi_vid = gir.body.iter().find_map(|n| match n {
            Node::Inst(Inst { result: Some(v), op: Op::Builtin(Builtin::ViewIndex) }) => Some(*v),
            _ => None,
        }).expect("expected Builtin::ViewIndex");
        assert!(u.is_uniform(vi_vid), "ViewIndex must be uniform");

        let mut res = Resources::default();
        let invs = vec![Invocation { view_index: 5, ..Default::default() }];
        let exports = run_graphics_with_resources(&gir, &invs, &mut res).unwrap();
        let idx = if stage == s::ShaderStage::Vertex { 4 } else { 0 };
        assert_eq!(exports[0][idx], 5, "ViewIndex 5 must appear in exports for {stage:?}");
    }

    // ViewIndex in Compute must fail cleanly in build and verify.
    let vi = s::Value { id: s::ValueId(1), ty: s::Type::I32 };
    let m_cs = spv_graphics_module(
        s::ShaderStage::Compute,
        vec![
            s::Inst { op: s::Op::LoadBuiltin(s::BuiltinKind::ViewIndex), result: Some(vi), source_spirv_offset: 0 },
            s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
        ],
        HashMap::new(),
        vec![],
    );
    assert!(build::build(&m_cs, 0).is_err());

    let mut f_cs = atrium_gir::Function {
        name: "cs_vi".into(),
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
    let v = f_cs.new_value(Ty::I32);
    f_cs.body = vec![
        Node::Inst(Inst { result: Some(v), op: Op::Builtin(Builtin::ViewIndex) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    assert!(verify::verify(&f_cs).is_err());
}

#[test]
fn gir_subpass_data_fragment_interp_and_non_fragment_rejected() {
    let img = s::Value { id: s::ValueId(1), ty: s::Type::Image(s::ImageDimensionality::SubpassData) };
    let dx = s::Value { id: s::ValueId(2), ty: s::Type::I32 };
    let dy = s::Value { id: s::ValueId(3), ty: s::Type::I32 };
    let off = s::Value { id: s::ValueId(4), ty: s::Type::Vec2(s::VecElement::I32) };
    let tex = s::Value { id: s::ValueId(5), ty: s::Type::Vec4(s::VecElement::F32) };
    let out_ptr = s::Value {
        id: s::ValueId(6),
        ty: s::Type::Pointer(s::StorageClass::Output, Box::new(tex.ty.clone())),
    };
    let insts = vec![
        s::Inst { op: s::Op::ImageHandle { set: 0, binding: 1 }, result: Some(img.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ConstInt { value: 1, kind: s::IntKind::I32 }, result: Some(dx.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ConstInt { value: -1, kind: s::IntKind::I32 }, result: Some(dy.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ConstVec(vec![dx, dy]), result: Some(off.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ImageRead { image: img, coord: off }, result: Some(tex.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::Store { ptr: out_ptr.clone(), value: tex }, result: None, source_spirv_offset: 0 },
        s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
    ];
    let mut outs = HashMap::new();
    outs.insert(out_ptr.id, 0);
    let m = spv_graphics_module(
        s::ShaderStage::Fragment,
        insts.clone(),
        outs,
        vec![s::UniformBinding {
            set: 0,
            binding: 1,
            offset: 0,
            ty: s::Type::Image(s::ImageDimensionality::SubpassData),
            array_len: None,
        }],
    );
    let gir = build::build(&m, 0).expect("Fragment SubpassData build must succeed");
    verify::verify(&gir).expect("Fragment SubpassData GIR must verify");

    // 4x4 attachment where pixel (x, y) stores [x as f32, y as f32, 0.25, 1.0].
    let mut texels = Vec::with_capacity(16);
    for y in 0..4 {
        for x in 0..4 {
            texels.push([x as f32, y as f32, 0.25, 1.0]);
        }
    }
    let mut res = Resources::default();
    res.images.insert((0, 1), ImageData::new_2d(4, 4, texels));
    // frag_coord = (1.5, 2.5) + offset (1, -1) -> texel (2, 1)
    let invs = vec![Invocation {
        frag_coord: [1.5, 2.5, 0.0, 1.0],
        ..Default::default()
    }];
    let exports = run_graphics_with_resources(&gir, &invs, &mut res).unwrap();
    let got: Vec<f32> = exports[0].iter().map(|b| f32::from_bits(*b)).collect();
    assert_eq!(got, vec![2.0, 1.0, 0.25, 1.0]);

    // Vertex stage SubpassData must fail in build and verify.
    let m_vs = spv_graphics_module(s::ShaderStage::Vertex, insts, HashMap::new(), vec![]);
    assert!(build::build(&m_vs, 0).is_err());

    let mut f_vs = atrium_gir::Function {
        name: "vs_subpass".into(),
        stage: Stage::Vertex,
        inputs: vec![],
        outputs: vec![Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) }],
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
    let z = f_vs.new_value(Ty::I32);
    let c = f_vs.new_value(Ty::V(Scalar::I32, 2));
    let out = f_vs.new_value(Ty::V(Scalar::F32, 4));
    f_vs.body = vec![
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c), op: Op::Construct(vec![z, z]) }),
        Node::Inst(Inst { result: Some(out), op: Op::ImageLoad { image: (0, 0), coord: c, lod: None, sample: None, dim: ImageDim::SubpassData } }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    assert!(verify::verify(&f_vs).is_err());
}

#[test]
fn gir_subpass_data_ms_and_disallowed_ops_rejected() {
    let img_ms = s::Value { id: s::ValueId(1), ty: s::Type::Image(s::ImageDimensionality::SubpassDataMs) };
    let img_no_ms = s::Value { id: s::ValueId(1), ty: s::Type::Image(s::ImageDimensionality::SubpassData) };
    let dx = s::Value { id: s::ValueId(2), ty: s::Type::I32 };
    let dy = s::Value { id: s::ValueId(3), ty: s::Type::I32 };
    let off = s::Value { id: s::ValueId(4), ty: s::Type::Vec2(s::VecElement::I32) };
    let samp = s::Value { id: s::ValueId(5), ty: s::Type::I32 };
    let tex = s::Value { id: s::ValueId(6), ty: s::Type::Vec4(s::VecElement::F32) };
    let qsize = s::Value { id: s::ValueId(7), ty: s::Type::Vec2(s::VecElement::U32) };
    let out_ptr = s::Value {
        id: s::ValueId(8),
        ty: s::Type::Pointer(s::StorageClass::Output, Box::new(tex.ty.clone())),
    };

    // Valid SubpassDataMs with ImageFetch + sample builds and verifies.
    let valid_ms = vec![
        s::Inst { op: s::Op::ImageHandle { set: 0, binding: 1 }, result: Some(img_ms.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ConstInt { value: 0, kind: s::IntKind::I32 }, result: Some(dx.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ConstInt { value: 0, kind: s::IntKind::I32 }, result: Some(dy.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ConstVec(vec![dx.clone(), dy.clone()]), result: Some(off.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ConstInt { value: 1, kind: s::IntKind::I32 }, result: Some(samp.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ImageFetch { image: img_ms.clone(), coord: off.clone(), lod: None, sample: Some(samp.clone()) }, result: Some(tex.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::Store { ptr: out_ptr.clone(), value: tex.clone() }, result: None, source_spirv_offset: 0 },
        s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
    ];
    let mut outs = HashMap::new();
    outs.insert(out_ptr.id, 0);
    let m_ok = spv_graphics_module(s::ShaderStage::Fragment, valid_ms, outs, vec![]);
    let gir_ok = build::build(&m_ok, 0).expect("Fragment SubpassDataMs build must succeed");
    verify::verify(&gir_ok).expect("Fragment SubpassDataMs GIR must verify");

    // Invalid combinations in build::build:
    let bad_cases = vec![
        // SubpassDataMs with ImageRead (no sample)
        vec![
            s::Inst { op: s::Op::ImageHandle { set: 0, binding: 0 }, result: Some(img_ms.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstInt { value: 0, kind: s::IntKind::I32 }, result: Some(dx.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstVec(vec![dx.clone(), dx.clone()]), result: Some(off.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ImageRead { image: img_ms.clone(), coord: off.clone() }, result: Some(tex.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
        ],
        // SubpassData (MS=0) with ImageFetch + sample
        vec![
            s::Inst { op: s::Op::ImageHandle { set: 0, binding: 0 }, result: Some(img_no_ms.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstInt { value: 0, kind: s::IntKind::I32 }, result: Some(dx.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstVec(vec![dx.clone(), dx.clone()]), result: Some(off.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstInt { value: 1, kind: s::IntKind::I32 }, result: Some(samp.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ImageFetch { image: img_no_ms.clone(), coord: off.clone(), lod: None, sample: Some(samp.clone()) }, result: Some(tex.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
        ],
        // SubpassDataMs with ImageFetch without sample
        vec![
            s::Inst { op: s::Op::ImageHandle { set: 0, binding: 0 }, result: Some(img_ms.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstInt { value: 0, kind: s::IntKind::I32 }, result: Some(dx.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstVec(vec![dx.clone(), dx.clone()]), result: Some(off.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ImageFetch { image: img_ms.clone(), coord: off.clone(), lod: None, sample: None }, result: Some(tex.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
        ],
        // ImageWrite on SubpassData
        vec![
            s::Inst { op: s::Op::ImageHandle { set: 0, binding: 0 }, result: Some(img_no_ms.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstInt { value: 0, kind: s::IntKind::I32 }, result: Some(dx.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstVec(vec![dx.clone(), dx.clone()]), result: Some(off.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ImageWrite { image: img_no_ms.clone(), coord: off.clone(), texel: tex.clone() }, result: None, source_spirv_offset: 0 },
            s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
        ],
        // ImageQuerySize on SubpassData
        vec![
            s::Inst { op: s::Op::ImageHandle { set: 0, binding: 0 }, result: Some(img_no_ms.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ImageQuerySize(img_no_ms), result: Some(qsize.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
        ],
        // SampledImageQuerySizeLod on SubpassDataMs
        vec![
            s::Inst { op: s::Op::ImageHandle { set: 0, binding: 0 }, result: Some(img_ms.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::ConstInt { value: 0, kind: s::IntKind::I32 }, result: Some(dx.clone()), source_spirv_offset: 0 },
            s::Inst { op: s::Op::SampledImageQuerySizeLod { image: img_ms, lod: dx }, result: Some(qsize), source_spirv_offset: 0 },
            s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
        ],
    ];
    for insts in bad_cases {
        let m = spv_graphics_module(s::ShaderStage::Fragment, insts, HashMap::new(), vec![]);
        assert!(build::build(&m, 0).is_err(), "invalid subpass IR must be rejected by build");
    }

    // verify::verify rejects mismatched sample presence on SubpassData vs SubpassDataMs.
    for (dim, has_sample) in [(ImageDim::SubpassData, true), (ImageDim::SubpassDataMs, false)] {
        let mut f_fs = atrium_gir::Function {
            name: "fs_bad_subpass".into(),
            stage: Stage::Fragment,
            inputs: vec![],
            outputs: vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) }],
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
        let z = f_fs.new_value(Ty::I32);
        let c = f_fs.new_value(Ty::V(Scalar::I32, 2));
        let out = f_fs.new_value(Ty::V(Scalar::F32, 4));
        f_fs.body = vec![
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
        assert!(verify::verify(&f_fs).is_err());
    }
}
