//! Vertex (NGG) and fragment shaders: SPIR-V → GIR → RDNA4. Every emitted
//! word must decode; the stage interface (exports, PS inputs) must match
//! what the pipeline sets up.

use atrium_rdna4_compiler::{asm::EXEC_LO, compile, listing, ps_input, Binary};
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
