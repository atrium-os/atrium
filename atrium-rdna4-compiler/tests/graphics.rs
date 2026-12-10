//! Vertex (NGG) and fragment shaders: SPIR-V → GIR → RDNA4. Every emitted
//! word must decode; the stage interface (exports, PS inputs) must match
//! what the pipeline sets up.

use atrium_rdna4_compiler::{
    asm::EXEC_LO, compile, compile_with, compile_with_fp16, listing, ps_input, Binary, Error,
    Options,
};
use atrium_rdna4_isa::{decode, Decoded};

fn build(name: &str) -> Binary {
    let bytes = std::fs::read(format!("{}/../atrium-gir/tests/shaders/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let opts = atrium_spv_frontend::Options { native_subgroups: true, builtin_blocks: true, ..Default::default() };
    let m = atrium_spv_frontend::translate_with_options(&bytes, &opts).unwrap();
    let mut g = atrium_gir::build::build(&m, 0).unwrap();
    atrium_gir::passes::optimize(&mut g);
    let b = compile(&g).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    let l = listing(&b.code);
    if std::env::var("RDNA4_LIST").is_ok() {
        println!("== {name}: {} dwords, {} VGPRs, {} SGPRs\n{l}", b.code.len(), b.vgprs, b.sgprs);
    }
    assert!(!l.contains('<'), "{name}: undecodable words\n{l}");
    b
}

#[test]
fn triangle_vertex() {
    let b = build("tri.vert.spv");
    assert_eq!(b.exports, vec![(12, 0xf)]);
    assert!(b.vgprs >= 5);
    assert_eq!(b.abi.user_sgprs(), 2);
}

#[test]
fn triangle_fragment() {
    let b = build("tri.frag.spv");
    assert_eq!(b.exports, vec![(0, 0xf)]);
    assert_eq!(b.ps_input_ena, ps_input::PERSP_CENTER);
}

#[test]
fn varyings() {
    let vs = build("tri_color.vert.spv");
    assert_eq!(vs.vs_params, vec![0, 1]);
    assert_eq!(vs.abi.user_sgprs(), 6);
    let ps = build("tri_color.frag.spv");
    assert_eq!(ps.ps_inputs, vec![(0, atrium_gir::Interp::Smooth), (1, atrium_gir::Interp::Flat)]);
    assert_eq!(ps.exports, vec![(0, 0xf)]);

    // The flat input is broadcast from lane zero, even on partially covered quads.
    // Use the listing's instruction boundaries to skip literal and DPP extension words.
    let instructions: Vec<_> = listing(&ps.code).lines().map(|line| {
        let (address, _) = line.split_once(':').unwrap();
        let pc: usize = address.trim().parse().unwrap();
        decode(&ps.code[pc..]).unwrap()
    }).collect();
    let field = |op: &Decoded, name| op.fields.iter().find(|(key, _)| *key == name).map(|(_, v)| *v);
    let exec = Some(u64::from(EXEC_LO));
    let expand = instructions.iter().position(|op| op.inst == "S_WQM_B32").expect("expand coverage");
    assert_eq!(field(&instructions[expand], "SDST"), exec);
    let saved = field(&instructions[expand], "SSRC0").unwrap();
    assert!(saved < u64::from(ps.sgprs), "coverage must be held in an allocated SGPR");
    let save = instructions[..expand].iter().rev().find(|op| field(op, "SDST") == Some(saved)).expect("save coverage");
    assert_eq!((save.inst, field(save, "SSRC0")), ("S_MOV_B32", exec));

    let inputs = &instructions[expand + 1..];
    let restore = inputs.iter().position(|op| field(op, "SDST") == exec).expect("restore exact coverage");
    assert_eq!((inputs[restore].inst, field(&inputs[restore], "SSRC0")), ("S_MOV_B32", Some(saved)));
    let whole_quad = &inputs[..restore];
    assert!(whole_quad.iter().all(|op| field(op, "SDST") != Some(saved)));
    assert!(whole_quad.iter().any(|op| op.inst == "DS_PARAM_LOAD"));
    let flat_broadcast = |op: &Decoded| op.inst == "V_MOV_B32" && field(op, "SRC0") == Some(250); // DPP16
    assert!(whole_quad.iter().any(flat_broadcast));
    let outside = instructions[..expand].iter().chain(&inputs[restore + 1..]);
    for op in outside {
        assert!(op.inst != "DS_PARAM_LOAD" && !op.inst.starts_with("V_INTERP_") && !flat_broadcast(op));
    }
    let compare = instructions.iter().position(|op| op.inst == "V_CMP_EQ_U32").expect("tag == 7");
    let export = instructions.iter().position(|op| op.inst == "EXPORT").expect("colour export");
    assert!(expand + 1 + restore < compare && compare < export);
}

#[test]
fn fragment_fp16_export_packs_two_vgprs() {
    let bytes = std::fs::read(format!(
        "{}/../atrium-gir/tests/shaders/tri.frag.spv",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let opts = atrium_spv_frontend::Options {
        native_subgroups: true,
        builtin_blocks: true,
        ..Default::default()
    };
    let m = atrium_spv_frontend::translate_with_options(&bytes, &opts).unwrap();
    let mut g = atrium_gir::build::build(&m, 0).unwrap();
    atrium_gir::passes::optimize(&mut g);

    let bin32 = compile_with(&g, &Options::default()).unwrap();
    assert_eq!(bin32.exports, vec![(0, 0xf)]);
    let dis32 = listing(&bin32.code);
    assert!(!dis32.contains('<'), "undecodable words:\n{dis32}");
    assert!(!dis32.contains("V_CVT_PK_RTZ_F16_F32"), "unexpected pack:\n{dis32}");

    let bin16 = compile_with_fp16(&g, &Options::default(), 1).unwrap();
    assert_eq!(bin16.exports, vec![(0, 0x3)]);
    let dis16 = listing(&bin16.code);
    assert!(!dis16.contains('<'), "undecodable words:\n{dis16}");
    assert!(!dis16.contains("V_CVT_PK_RTZ_F16_F32"), "expected const FP16 fold:\n{dis16}");
    assert!(dis16.contains("0x3c003c00") && dis16.contains("0x3c000000"), "{dis16}");
    assert!(dis16.contains("EXPORT"), "missing EXPORT:\n{dis16}");
}

#[test]
fn fragment_fp16_export_pads_narrow_f32_and_rejects_int() {
    use atrium_gir::{Function, Inst, Node, Op, Output, OutputKind, Scalar, Stage, Ty};

    for comps in [1u8, 2u8] {
        let out_ty = if comps == 1 { Ty::F32 } else { Ty::V(Scalar::F32, comps) };
        let mut f = Function {
            name: format!("frag_f32x{comps}"),
            stage: Stage::Fragment,
            inputs: vec![],
            outputs: vec![Output {
                kind: OutputKind::Location(0),
                ty: out_ty,
            }],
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
        let half = f.new_value(Ty::F32);
        f.body.push(Node::Inst(Inst {
            result: Some(half),
            op: Op::Const(0.5f32.to_bits()),
        }));
        let out_val = if comps == 1 {
            half
        } else {
            let v = f.new_value(out_ty);
            f.body.push(Node::Inst(Inst {
                result: Some(v),
                op: Op::Construct(vec![half; comps as usize]),
            }));
            v
        };
        f.body.push(Node::Inst(Inst {
            result: None,
            op: Op::Export(vec![out_val]),
        }));
        f.body.push(Node::Inst(Inst {
            result: None,
            op: Op::Return,
        }));

        let bin = compile_with_fp16(&f, &Options::default(), 1).unwrap();
        assert_eq!(bin.exports, vec![(0, 0x3)]);
        let dis = listing(&bin.code);
        assert!(!dis.contains('<'), "undecodable words:\n{dis}");
        assert!(!dis.contains("V_CVT_PK_RTZ_F16_F32"), "expected constant FP16 fold:\n{dis}");
        assert!(dis.contains("0x00003800") || dis.contains("0x38003800"), "{dis}");
        assert!(dis.contains("EXPORT"), "{dis}");
    }

    let mut fi = Function {
        name: "frag_i32".into(),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs: vec![Output {
            kind: OutputKind::Location(0),
            ty: Ty::V(Scalar::I32, 4),
        }],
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
    let one = fi.new_value(Ty::I32);
    let vec_i = fi.new_value(Ty::V(Scalar::I32, 4));
    fi.body.push(Node::Inst(Inst {
        result: Some(one),
        op: Op::Const(1),
    }));
    fi.body.push(Node::Inst(Inst {
        result: Some(vec_i),
        op: Op::Construct(vec![one; 4]),
    }));
    fi.body.push(Node::Inst(Inst {
        result: None,
        op: Op::Export(vec![vec_i]),
    }));
    fi.body.push(Node::Inst(Inst {
        result: None,
        op: Op::Return,
    }));

    let err = compile_with_fp16(&fi, &Options::default(), 1)
        .expect_err("integer output must reject fp16 export");
    assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
}

#[test]
fn fragment_smooth_wave64_clean_prologue_epilogue() {
    use atrium_gir::{Function, Input, Inst, Interp, Node, Op, Output, OutputKind, Scalar, Space, Stage, Ty};

    // Straight-line smooth varying fragment shader matching W3_GRAPHICS.
    let mut f = Function {
        name: "smooth_col_fs".into(),
        stage: Stage::Fragment,
        inputs: vec![Input {
            location: 0,
            ty: Ty::V(Scalar::F32, 4),
            interp: Interp::Smooth,
        }],
        outputs: vec![Output {
            kind: OutputKind::Location(0),
            ty: Ty::V(Scalar::F32, 4),
        }],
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
    let col = f.new_value(Ty::V(Scalar::F32, 4));
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(col), op: Op::Load(Space::Input(0), z) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![col]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile_with_fp16(&f, &Options { ps_wave64: true, ..Default::default() }, 1).unwrap();
    assert!(bin.wave64_safe, "expected smooth straight-line PS to be wave64_safe");
    assert_eq!(bin.exports, vec![(0, 0x3)]);
    let dis = listing(&bin.code);
    assert!(!dis.contains('<'), "undecodable words:\n{dis}");
    assert!(dis.contains("S_WQM_B64"), "expected S_WQM_B64:\n{dis}");
    assert!(!dis.contains("S_WQM_B32"), "unexpected S_WQM_B32:\n{dis}");
    assert!(!dis.contains("S_OR_B32"), "unexpected S_OR_B32 exec/ret overhead:\n{dis}");
    assert!(dis.contains("EXPORT"), "missing EXPORT:\n{dis}");

    // Shader with Discard or control flow (Select/Cmp) must fall back cleanly to Wave32.
    let bytes = std::fs::read(format!(
        "{}/../atrium-gir/tests/shaders/tri_color.frag.spv",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let opts = atrium_spv_frontend::Options { native_subgroups: true, builtin_blocks: true, ..Default::default() };
    let m = atrium_spv_frontend::translate_with_options(&bytes, &opts).unwrap();
    let mut g = atrium_gir::build::build(&m, 0).unwrap();
    atrium_gir::passes::optimize(&mut g);
    let fb = compile_with(&g, &Options { ps_wave64: true, ..Default::default() }).unwrap();
    assert!(!fb.wave64_safe, "branched tri_color FS must fall back to Wave32");
    let fb_dis = listing(&fb.code);
    assert!(fb_dis.contains("S_WQM_B32"), "expected Wave32 fallback:\n{fb_dis}");
    assert!(!fb_dis.contains("S_WQM_B64"), "unexpected Wave64 op after fallback:\n{fb_dis}");
}

#[test]
fn fragment_smooth_wave64_fma_mix_dpp_matches_radv_16_ops() {
    use atrium_gir::{Function, Input, Inst, Interp, Node, Op, Output, OutputKind, Scalar, Space, Stage, Ty};

    let mut f = Function {
        name: "smooth_col_fs_mix".into(),
        stage: Stage::Fragment,
        inputs: vec![Input {
            location: 0,
            ty: Ty::V(Scalar::F32, 4),
            interp: Interp::Smooth,
        }],
        outputs: vec![Output {
            kind: OutputKind::Location(0),
            ty: Ty::V(Scalar::F32, 4),
        }],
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
    let col = f.new_value(Ty::V(Scalar::F32, 4));
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(col), op: Op::Load(Space::Input(0), z) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![col]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile_with_fp16(
        &f,
        &Options {
            ps_wave64: true,
            ps_fma_mix: true,
            ..Default::default()
        },
        1,
    )
    .unwrap();
    assert!(bin.wave64_safe);
    assert_eq!(bin.exports, vec![(0, 0x3)]);
    let dis = listing(&bin.code);
    assert!(!dis.contains('<'), "undecodable words:\n{dis}");
    assert_eq!(dis.matches("V_FMA_MIXLO_F16").count(), 2, "{dis}");
    assert_eq!(dis.matches("V_FMA_MIXHI_F16").count(), 2, "{dis}");
    assert!(!dis.contains("V_INTERP_P2_F32"), "unexpected P2:\n{dis}");
    assert!(!dis.contains("V_CVT_PK_RTZ_F16_F32"), "unexpected cvt_pk:\n{dis}");
    assert!(dis.contains("S_WQM_B64"), "{dis}");
    assert!(dis.contains("EXPORT"), "{dis}");
    assert!(bin.vgprs <= 12, "expected <= 12 vgprs (single Wave64 granule <= 3), got {}:\n{dis}", bin.vgprs);
}

#[test]
fn fragment_direct_fp16_pack_folds_const_pairs_and_prepacked_i32x2_skips_cvt() {
    use atrium_gir::{Function, Input, Inst, Interp, Node, Op, Output, OutputKind, Scalar, Space, Stage, Ty};

    // 1. Straight-line PS exporting vec4(u, v, 1.0, 1.0): (1.0, 1.0) folds directly to 0x3c00_3c00.
    let mut f = Function {
        name: "direct_fp16_const_fold".into(),
        stage: Stage::Fragment,
        inputs: vec![Input {
            location: 0,
            ty: Ty::V(Scalar::F32, 2),
            interp: Interp::Smooth,
        }],
        outputs: vec![Output {
            kind: OutputKind::Location(0),
            ty: Ty::V(Scalar::F32, 4),
        }],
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
    let uv = f.new_value(Ty::V(Scalar::F32, 2));
    let u = f.new_value(Ty::F32);
    let v = f.new_value(Ty::F32);
    let one = f.new_value(Ty::F32);
    let col = f.new_value(Ty::V(Scalar::F32, 4));
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(uv), op: Op::Load(Space::Input(0), z) }));
    f.body.push(Node::Inst(Inst { result: Some(u), op: Op::Extract(uv, 0) }));
    f.body.push(Node::Inst(Inst { result: Some(v), op: Op::Extract(uv, 1) }));
    f.body.push(Node::Inst(Inst { result: Some(one), op: Op::Const(1.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(col), op: Op::Construct(vec![u, v, one, one]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![col]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile_with_fp16(&f, &Options { ps_wave64: true, ..Default::default() }, 1).unwrap();
    assert!(bin.wave64_safe);
    assert_eq!(bin.exports, vec![(0, 0x3)]);
    let dis = listing(&bin.code);
    assert!(!dis.contains('<'), "undecodable words:\n{dis}");
    assert_eq!(dis.matches("V_CVT_PK_RTZ_F16_F32").count(), 1, "expected only 1 cvt_pk:\n{dis}");
    assert!(dis.contains("0x3c003c00"), "expected folded 1.0/1.0 f16 pair:\n{dis}");

    // 2. Pre-packed V(I32, 2) FP16 export emits en=0x3 with zero V_CVT_PK_RTZ_F16_F32 instructions.
    let mut g = Function {
        name: "prepacked_fp16_ps".into(),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs: vec![Output {
            kind: OutputKind::Location(0),
            ty: Ty::V(Scalar::I32, 2),
        }],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![],
        push_bytes: 8,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let pz = g.new_value(Ty::I32);
    let pk = g.new_value(Ty::V(Scalar::I32, 2));
    g.body.push(Node::Inst(Inst { result: Some(pz), op: Op::Const(0) }));
    g.body.push(Node::Inst(Inst { result: Some(pk), op: Op::Load(Space::Push, pz) }));
    g.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![pk]) }));
    g.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin_pk = compile_with_fp16(
        &g,
        &Options {
            ps_wave64: true,
            inline_push_constants: true,
            ..Default::default()
        },
        1,
    )
    .unwrap();
    assert!(bin_pk.wave64_safe);
    assert_eq!(bin_pk.abi.inline_push_dwords, 2);
    assert_eq!(bin_pk.exports, vec![(0, 0x3)]);
    let dis_pk = listing(&bin_pk.code);
    assert!(!dis_pk.contains('<'), "undecodable words:\n{dis_pk}");
    assert!(!dis_pk.contains("V_CVT_PK_RTZ_F16_F32"), "unexpected cvt_pk:\n{dis_pk}");
    assert!(!dis_pk.contains("S_LOAD"), "unexpected S_LOAD:\n{dis_pk}");
}
