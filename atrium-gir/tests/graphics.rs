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
