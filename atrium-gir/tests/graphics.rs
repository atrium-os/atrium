//! Vertex and fragment shaders: SPIR-V → GIR, run on the interpreter.

use atrium_gir::interp::{run_graphics, Buffers, Invocation};
use atrium_gir::{OutputKind, Stage};

fn build(name: &str) -> atrium_gir::Function {
    let bytes = std::fs::read(format!("{}/tests/shaders/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let opts = atrium_spv_frontend::Options { native_subgroups: true, builtin_blocks: true, ..Default::default() };
    let m = atrium_spv_frontend::translate_with_options(&bytes, &opts).unwrap();
    let mut g = atrium_gir::build::build(&m, 0).unwrap();
    let before = g.clone();
    atrium_gir::passes::optimize(&mut g);
    if std::env::var("GIR_DUMP").is_ok() {
        eprintln!("== {name}\n{before}\n-- optimised\n{g}");
    }
    g
}

fn f(x: u32) -> f32 {
    f32::from_bits(x)
}

/// The 7b triangle's vertex shader, from GLSL: positions by vertex index.
#[test]
fn triangle_vertex() {
    let g = build("tri.vert.spv");
    assert_eq!(g.stage, Stage::Vertex);
    assert_eq!(g.outputs.len(), 1);
    assert_eq!(g.outputs[0].kind, OutputKind::Position);
    let invs: Vec<Invocation> = (0..4).map(|i| Invocation { vertex_index: i, ..Default::default() }).collect();
    let out = run_graphics(&g, &invs, &mut Buffers::new()).unwrap();
    let want = [[-0.5, -0.5], [0.5, -0.5], [0.25, 0.75], [-0.5, -0.5]];
    for (i, o) in out.iter().enumerate() {
        assert_eq!(o.len(), 4);
        assert_eq!([f(o[0]), f(o[1]), f(o[2]), f(o[3])], [want[i][0], want[i][1], 0.0, 1.0], "vertex {i}");
    }
}

/// A constant colour to location 0.
#[test]
fn triangle_fragment() {
    let g = build("tri.frag.spv");
    assert_eq!(g.stage, Stage::Fragment);
    assert_eq!(g.outputs.len(), 1);
    assert_eq!(g.outputs[0].kind, OutputKind::Location(0));
    let out = run_graphics(&g, &[Invocation::default()], &mut Buffers::new()).unwrap();
    assert_eq!(out[0].iter().map(|x| f(*x)).collect::<Vec<_>>(), [1.0, 1.0, 0.0, 1.0]);
}

/// Varyings: a colour per vertex and a flat integer.
#[test]
fn varyings() {
    let vs = build("tri_color.vert.spv");
    let kinds: Vec<OutputKind> = vs.outputs.iter().map(|o| o.kind).collect();
    assert_eq!(kinds, [OutputKind::Position, OutputKind::Location(0), OutputKind::Location(1)]);
    let invs: Vec<Invocation> = (0..3).map(|i| Invocation { vertex_index: i, ..Default::default() }).collect();
    let out = run_graphics(&vs, &invs, &mut Buffers::new()).unwrap();
    assert_eq!(out[1][4..], [0.0f32.to_bits(), 1.0f32.to_bits(), 0.0f32.to_bits(), 7]);

    let ps = build("tri_color.frag.spv");
    assert_eq!(ps.inputs.len(), 2);
    assert_eq!((ps.inputs[0].location, ps.inputs[0].interp), (0, atrium_gir::Interp::Smooth));
    assert_eq!((ps.inputs[1].location, ps.inputs[1].interp), (1, atrium_gir::Interp::Flat));
    let inv = Invocation { inputs: vec![vec![0.25f32.to_bits(), 0.5f32.to_bits(), 0.125f32.to_bits()], vec![7]], ..Default::default() };
    let out = run_graphics(&ps, &[inv], &mut Buffers::new()).unwrap();
    assert_eq!(out[0].iter().map(|x| f(*x)).collect::<Vec<_>>(), [0.25, 0.5, 0.125, 1.0]);
}

#[test]
fn image_sample_dref_bias_2d_array_cube_gir_and_interp() {
    use atrium_gir::*;

    let mut f = Function {
        name: "fs_img".into(),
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
    let c_half = f.new_value(Ty::F32);
    let c_zero = f.new_value(Ty::F32);
    let c_one = f.new_value(Ty::F32);
    let uv = f.new_value(Ty::V(Scalar::F32, 2));
    let uvw = f.new_value(Ty::V(Scalar::F32, 3));
    let s_arr = f.new_value(Ty::V(Scalar::F32, 4));
    let s_cube = f.new_value(Ty::V(Scalar::F32, 4));
    let d_imp = f.new_value(Ty::F32);
    let d_exp = f.new_value(Ty::F32);
    let r0 = f.new_value(Ty::F32);
    let r1 = f.new_value(Ty::F32);
    let out_v = f.new_value(Ty::V(Scalar::F32, 4));

    f.body.push(Node::Inst(Inst { result: Some(c_half), op: Op::Const(0.5f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(c_zero), op: Op::Const(0.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(c_one), op: Op::Const(1.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(uv), op: Op::Construct(vec![c_half, c_half]) }));
    f.body.push(Node::Inst(Inst { result: Some(uvw), op: Op::Construct(vec![c_half, c_half, c_one]) }));
    f.body.push(Node::Inst(Inst {
        result: Some(s_arr),
        op: Op::ImageSampleBias { image: (0, 0), sampler: (0, 10), coord: uvw, bias: c_half, dim: ImageDim::Dim2DArray },
    }));
    f.body.push(Node::Inst(Inst {
        result: Some(s_cube),
        op: Op::ImageSampleLod { image: (0, 1), sampler: (0, 10), coord: uvw, lod: c_zero, dim: ImageDim::Cube },
    }));
    f.body.push(Node::Inst(Inst {
        result: Some(d_imp),
        op: Op::ImageSampleDref { image: (0, 2), sampler: (0, 11), coord: uv, dref: c_half, lod: None, dim: ImageDim::Dim2D },
    }));
    f.body.push(Node::Inst(Inst {
        result: Some(d_exp),
        op: Op::ImageSampleDref { image: (0, 2), sampler: (0, 11), coord: uv, dref: c_one, lod: Some(c_zero), dim: ImageDim::Dim2D },
    }));
    f.body.push(Node::Inst(Inst { result: Some(r0), op: Op::Extract(s_arr, 0) }));
    f.body.push(Node::Inst(Inst { result: Some(r1), op: Op::Extract(s_cube, 0) }));
    f.body.push(Node::Inst(Inst { result: Some(out_v), op: Op::Construct(vec![r0, r1, d_imp, d_exp]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![out_v]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    atrium_gir::passes::optimize(&mut f);
    atrium_gir::verify::verify(&f).unwrap();
    let text = format!("{f}");
    assert!(text.contains("image_sample_bias.Dim2DArray"), "{text}");
    assert!(text.contains("image_sample_lod.Cube"), "{text}");
    assert!(text.contains("image_sample_dref.Dim2D"), "{text}");

    let mut res = atrium_gir::interp::Resources::default();
    res.images.insert((0, 0), atrium_gir::interp::ImageData::new_2d(1, 1, vec![[0.25, 0.0, 0.0, 1.0]]));
    res.images.insert((0, 1), atrium_gir::interp::ImageData::new_2d(1, 1, vec![[0.50, 0.0, 0.0, 1.0]]));
    res.images.insert((0, 2), atrium_gir::interp::ImageData::new_2d(1, 1, vec![[0.75, 0.0, 0.0, 1.0]]));
    let outs = atrium_gir::interp::run_graphics_with_resources(&f, &[Invocation::default()], &mut res).unwrap();
    let c: [f32; 4] = std::array::from_fn(|k| f32::from_bits(outs[0][k]));
    assert_eq!(c, [0.25, 0.50, 1.0, 0.0]);
}

#[test]
fn wave35_shader_record_matrices_lower_to_gir() {
    use atrium_spv_ir as s;

    for &(cols, rows, ref ty) in &[
        (2u8, 2u8, s::Type::Mat2(s::VecElement::F32)),
        (2, 3, s::Type::Mat2x3(s::VecElement::F32)),
        (3, 2, s::Type::Mat3x2(s::VecElement::F32)),
        (3, 3, s::Type::Mat3(s::VecElement::F32)),
        (4, 2, s::Type::Mat4x2(s::VecElement::F32)),
    ] {
        let mut blk = std::collections::HashMap::new();
        let ptr_mat = s::Type::Pointer(s::StorageClass::ShaderRecordBuffer, Box::new(ty.clone()));
        let ptr_pay = s::Type::Pointer(s::StorageClass::IncomingRayPayload, Box::new(s::Type::F32));
        let col_ty = ty.matrix_col_type().unwrap();

        let v_mat_ptr = s::Value { id: s::ValueId(1), ty: ptr_mat };
        let v_mat = s::Value { id: s::ValueId(2), ty: ty.clone() };
        let v_t = s::Value { id: s::ValueId(3), ty: ty.clone() };
        let v_col = s::Value { id: s::ValueId(4), ty: col_ty };
        let v_elem = s::Value { id: s::ValueId(5), ty: s::Type::F32 };
        let v_pay = s::Value { id: s::ValueId(6), ty: ptr_pay };

        let mut insts = vec![
            s::Inst { result: Some(v_mat.clone()), op: s::Op::Load(v_mat_ptr), source_spirv_offset: 0 },
        ];
        let src_mat = if cols == rows {
            insts.push(s::Inst { result: Some(v_t.clone()), op: s::Op::Transpose(v_mat), source_spirv_offset: 4 });
            v_t
        } else {
            v_mat
        };
        insts.push(s::Inst {
            result: Some(v_col.clone()),
            op: s::Op::VectorExtract { vector: src_mat, index: 1 },
            source_spirv_offset: 8,
        });
        insts.push(s::Inst {
            result: Some(v_elem.clone()),
            op: s::Op::VectorExtract { vector: v_col, index: 1 },
            source_spirv_offset: 12,
        });
        insts.push(s::Inst {
            result: None,
            op: s::Op::Store { ptr: v_pay, value: v_elem },
            source_spirv_offset: 16,
        });
        insts.push(s::Inst { result: None, op: s::Op::Return, source_spirv_offset: 20 });

        blk.insert(s::BlockId(0), s::Block { id: s::BlockId(0), kind: s::BlockKind::Linear, insts });
        let spv_mod = s::Module {
            push_constants_size: 0,
            uniforms: vec![],
            vertex_inputs: vec![],
            varyings: vec![],
            entry_points: vec![s::EntryPoint {
                name: "main".into(),
                stage: s::ShaderStage::ClosestHit,
                function_index: 0,
            }],
            functions: vec![s::Function {
                name: "main".into(),
                stage: s::ShaderStage::ClosestHit,
                params: vec![],
                return_type: s::Type::Void,
                entry_block: s::BlockId(0),
                blocks: blk,
                ssbo_bindings: Default::default(),
                ubo_bindings: Default::default(),
                output_varying_byte_offset: Default::default(),
                input_varying_byte_offset: Default::default(),
                frag_depth_output: None,
                sample_mask_output: None,
                varying_output_bytes: 0,
                scratch_bytes: 0,
                descriptor_arrays: vec![],
                local_size: None,
                workgroup_size: 0,
                workgroup_var_offset: Default::default(),
            }],
        };
        let mut gir_fn = atrium_gir::build::build(&spv_mod, 0).expect("gir build");
        atrium_gir::passes::optimize(&mut gir_fn);
        atrium_gir::verify::verify(&gir_fn).expect("gir verify");
        assert!(gir_fn.has_explicit_rt_storage_classes);
        assert_eq!(gir_fn.incoming_ray_payload, Some(0));
    }
}

#[test]
fn wave41_int_sample_lod_and_image_gather_lower_and_verify() {
    use atrium_gir::*;
    use atrium_spv_ir as s;

    let mut blk = std::collections::HashMap::new();
    let si_val = s::Value { id: s::ValueId(1), ty: s::Type::SampledImage(s::ImageDimensionality::Dim2D) };
    let u0 = s::Value { id: s::ValueId(2), ty: s::Type::F32 };
    let u1 = s::Value { id: s::ValueId(3), ty: s::Type::F32 };
    let uv = s::Value { id: s::ValueId(4), ty: s::Type::Vec2(s::VecElement::F32) };
    let comp = s::Value { id: s::ValueId(5), ty: s::Type::I32 };
    let g_res = s::Value { id: s::ValueId(6), ty: s::Type::Vec4(s::VecElement::I32) };
    let g_elem = s::Value { id: s::ValueId(7), ty: s::Type::I32 };
    let ptr_pay = s::Type::Pointer(s::StorageClass::IncomingRayPayload, Box::new(s::Type::I32));
    let pay_val = s::Value { id: s::ValueId(8), ty: ptr_pay };

    let insts = vec![
        s::Inst { result: Some(si_val.clone()), op: s::Op::ImageHandle { set: 0, binding: 0 }, source_spirv_offset: 0 },
        s::Inst { result: Some(u0.clone()), op: s::Op::ConstFloat { value: 0.5, kind: s::FloatKind::F32 }, source_spirv_offset: 4 },
        s::Inst { result: Some(u1.clone()), op: s::Op::ConstFloat { value: 0.5, kind: s::FloatKind::F32 }, source_spirv_offset: 8 },
        s::Inst { result: Some(uv.clone()), op: s::Op::ConstVec(vec![u0, u1]), source_spirv_offset: 12 },
        s::Inst { result: Some(comp.clone()), op: s::Op::ConstInt { value: 2, kind: s::IntKind::I32 }, source_spirv_offset: 16 },
        s::Inst { result: Some(g_res.clone()), op: s::Op::ImageGather { sampled_image: si_val, coord: uv, component: comp }, source_spirv_offset: 20 },
        s::Inst { result: Some(g_elem.clone()), op: s::Op::VectorExtract { vector: g_res, index: 0 }, source_spirv_offset: 24 },
        s::Inst { result: None, op: s::Op::Store { ptr: pay_val, value: g_elem }, source_spirv_offset: 28 },
        s::Inst { result: None, op: s::Op::Return, source_spirv_offset: 32 },
    ];
    blk.insert(s::BlockId(0), s::Block { id: s::BlockId(0), kind: s::BlockKind::Linear, insts });
    let spv_mod = s::Module {
        push_constants_size: 0,
        uniforms: vec![],
        vertex_inputs: vec![],
        varyings: vec![],
        entry_points: vec![s::EntryPoint {
            name: "main".into(),
            stage: s::ShaderStage::ClosestHit,
            function_index: 0,
        }],
        functions: vec![s::Function {
            name: "main".into(),
            stage: s::ShaderStage::ClosestHit,
            params: vec![],
            return_type: s::Type::Void,
            entry_block: s::BlockId(0),
            blocks: blk,
            ssbo_bindings: Default::default(),
            ubo_bindings: Default::default(),
            output_varying_byte_offset: Default::default(),
            input_varying_byte_offset: Default::default(),
            frag_depth_output: None,
            sample_mask_output: None,
            varying_output_bytes: 0,
            scratch_bytes: 0,
            descriptor_arrays: vec![],
            local_size: None,
            workgroup_size: 0,
            workgroup_var_offset: Default::default(),
        }],
    };
    let mut gir_fn = atrium_gir::build::build(&spv_mod, 0).expect("ImageGather GIR build");
    atrium_gir::passes::optimize(&mut gir_fn);
    atrium_gir::verify::verify(&gir_fn).expect("ImageGather GIR verify");
    let text = format!("{gir_fn}");
    assert!(text.contains("image_gather.Dim2D"), "{text}");

    // Integer ImageSampleLod on Cube also verifies cleanly.
    let mut cf = Function {
        name: "int_cube_lod".into(),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs: vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::I32, 4) }],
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
    let fz = cf.new_value(Ty::F32);
    let fo = cf.new_value(Ty::F32);
    let uvw = cf.new_value(Ty::V(Scalar::F32, 3));
    let iv = cf.new_value(Ty::V(Scalar::I32, 4));
    cf.body = vec![
        Node::Inst(Inst { result: Some(fz), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(fo), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(uvw), op: Op::Construct(vec![fz, fz, fo]) }),
        Node::Inst(Inst {
            result: Some(iv),
            op: Op::ImageSampleLod { image: (0, 0), sampler: (0, 0), coord: uvw, lod: fz, dim: ImageDim::Cube },
        }),
        Node::Inst(Inst { result: None, op: Op::Export(vec![iv]) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    atrium_gir::verify::verify(&cf).expect("integer ImageSampleLod Cube must verify");
}
