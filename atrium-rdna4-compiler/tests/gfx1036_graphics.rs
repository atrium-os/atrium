//! RDNA2 (gfx1036) graphics: Ludus's three shaders (ludus-render/shaders)
//! compile for the iGPU, every word decodes with AMD's RDNA2 tables, and
//! (when `llvm-mc-19` is installed) LLVM's gfx1036 disassembler accepts it.

use atrium_rdna4_compiler::vertex_fetch::{self, VertexAttribute};
use atrium_rdna4_compiler::{Options, Target};
use atrium_rdna4_isa::RDNA2;

fn gir(name: &str) -> Option<atrium_gir::Function> {
    let bytes = std::fs::read(format!("{}/../ludus-render/shaders/{name}.spv", env!("CARGO_MANIFEST_DIR"))).ok()?;
    let m = atrium_spv_frontend::translate(&bytes).unwrap();
    let mut g = atrium_gir::build::build(&m, 0).unwrap();
    atrium_gir::passes::optimize(&mut g);
    Some(g)
}

fn attr(location: u32, format: u32, offset: u32, stride: u32) -> VertexAttribute {
    VertexAttribute { location, binding: 0, format, offset, stride, per_instance: false, divisor: 1 }
}

/// Varyings (vertex stage) or colour targets (fragment stage).
fn locations(g: &atrium_gir::Function) -> usize {
    g.outputs.iter().filter(|o| matches!(o.kind, atrium_gir::OutputKind::Location(_))).count()
}

fn components(ty: &atrium_gir::Ty) -> usize {
    match ty {
        atrium_gir::Ty::V(_, n) => *n as usize,
        _ => 1,
    }
}

const R32G32B32_SFLOAT: u32 = 106;
const R32G32_SFLOAT: u32 = 103;

#[test]
fn ludus_shaders_compile_for_gfx1036() {
    let o = Options { target: Target::Gfx1036, ..Default::default() };
    let mut seen = 0;
    for (name, attrs) in [
        ("shadow.vert", vec![attr(0, R32G32B32_SFLOAT, 0, 12)]),
        ("scene.vert", vec![attr(0, R32G32B32_SFLOAT, 0, 32), attr(1, R32G32_SFLOAT, 12, 32), attr(8, R32G32B32_SFLOAT, 20, 32)]),
        ("scene.frag", vec![]),
    ] {
        let Some(g) = gir(name) else { continue };
        seen += 1;
        let b = if attrs.is_empty() {
            atrium_rdna4_compiler::compile_with(&g, &o)
        } else {
            vertex_fetch::compile_with(&g, &attrs, &o)
        };
        let b = b.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let ops = decode(name, &b.code);
        assert!(ops.contains(&"S_ENDPGM") && ops.ends_with(&["S_CODE_END"; 64]), "{name}: no s_endpgm or padding");
        for op in &ops {
            assert!(!op.starts_with("S_WAIT_") && !op.contains("_NOT1_") && !op.starts_with("DS_PARAM") && !op.starts_with("BUFFER_STORE"), "{name}: GFX11+ op {op}");
        }
        let exps = ops.iter().filter(|o| **o == "EXP").count();
        if name.ends_with(".vert") {
            // Primitive, position, then one parameter per varying.
            let params = locations(&g);
            assert_eq!(params > 0, name == "scene.vert", "{name}: varyings");
            assert_eq!(exps, 2 + params, "{name}: exports");
            assert!(ops.contains(&"S_SENDMSG"), "{name}: no GS_ALLOC_REQ");
        } else {
            // One export a colour target; every smooth input component is
            // interpolated in two steps.
            let lanes: usize = g.inputs.iter().filter(|i| i.interp == atrium_gir::Interp::Smooth).map(|i| components(&i.ty)).sum();
            assert!(lanes > 0 && locations(&g) > 0, "{name}: {lanes} smooth components");
            assert_eq!(exps, locations(&g), "{name}: exports");
            assert_eq!(ops.iter().filter(|o| **o == "V_INTERP_P1_F32").count(), lanes, "{name}: P1");
            assert_eq!(ops.iter().filter(|o| **o == "V_INTERP_P2_F32").count(), lanes, "{name}: P2");
            assert!(ops.iter().any(|o| o.starts_with("IMAGE_SAMPLE")), "{name}: no texture sample");
        }
        if let Some(text) = llvm_mc(&b.code) {
            assert!(!text.contains("warning") && !text.contains("invalid"), "{name}: llvm-mc gfx1036 rejects\n{text}");
            let n = text.lines().filter(|l| l.starts_with('\t') && !l.trim_start().starts_with('.')).count();
            assert_eq!(n, ops.len(), "{name}: llvm-mc decodes {n} instructions, the RDNA2 tables {}", ops.len());
            if let Ok(dir) = std::env::var("GFX1036_DUMP") {
                std::fs::write(format!("{dir}/{name}.s"), &text).unwrap();
            }
        }
        eprintln!("{name}: {} dwords, {} VGPRs, {} SGPRs", b.code.len(), b.vgprs, b.sgprs);
    }
    assert!(seen > 0, "no Ludus shaders found (run ludus-render/shaders/build.sh)");
}

fn decode(name: &str, code: &[u32]) -> Vec<&'static str> {
    let mut at = 0;
    let mut out = vec![];
    while at < code.len() {
        let d = RDNA2.decode(&code[at..]).unwrap_or_else(|e| panic!("{name}: word {at} ({:#010x}) does not decode: {e:?}", code[at]));
        out.push(d.inst);
        let lit = d.fields.iter().any(|(f, v)| matches!(*f, "SRC0" | "SRC1" | "SRC2" | "SSRC0" | "SSRC1") && *v == 255);
        // VOP1 with SRC0 = 0xfa carries a DPP16 dword.
        let dpp = d.fields.iter().any(|(f, v)| *f == "SRC0" && *v == 250) && d.words == 1;
        at += d.words + usize::from(lit) + usize::from(dpp);
    }
    out
}

fn llvm_mc(code: &[u32]) -> Option<String> {
    use std::io::Write;
    let hex: String = code.iter().flat_map(|d| d.to_le_bytes()).map(|b| format!("0x{b:02x} ")).collect();
    let mut c = std::process::Command::new("llvm-mc-19")
        .args(["--disassemble", "-triple=amdgcn", "-mcpu=gfx1036"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    c.stdin.take()?.write_all(hex.as_bytes()).ok()?;
    let o = c.wait_with_output().ok()?;
    Some(format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

/// FP16 colour exports on gfx1036 are `EXP ... COMPR` with two VGPRs of
/// f16 pairs (EN 0xf), what `SPI_SHADER_FP16_ABGR` and RB+'s 8-bit
/// down-conversion need. The other target stays a 32-bit export.
#[test]
fn fp16_colour_exports_are_compressed_on_gfx1036() {
    let Some(g) = gir("scene.frag") else { return };
    let o = Options { target: Target::Gfx1036, ..Default::default() };
    let b = atrium_rdna4_compiler::compile_with_fp16(&g, &o, 0b01).unwrap();
    let ops = decode("scene.frag fp16", &b.code);
    let exps: Vec<&[u32]> = (0..b.code.len())
        .filter(|&i| RDNA2.decode(&b.code[i..]).is_ok_and(|d| d.inst == "EXP" && d.words == 2))
        .map(|i| &b.code[i..i + 2])
        .collect();
    assert_eq!(ops.iter().filter(|o| **o == "EXP").count(), locations(&g));
    let compr: Vec<bool> = exps.iter().map(|w| w[0] & 1 << 10 != 0).collect();
    assert!(compr.contains(&true) && compr.contains(&false), "one compressed export: {compr:?}");
    for w in &exps {
        if w[0] & 1 << 10 != 0 {
            assert_eq!(w[0] & 0xf, 0xf, "EN");
            assert_eq!((w[0] >> 4) & 0x3f, 0, "MRT0");
        }
    }
    assert_eq!(ops.iter().filter(|o| **o == "V_CVT_PKRTZ_F16_F32").count(), 2, "{ops:?}");
    if let Some(text) = llvm_mc(&b.code) {
        assert!(!text.contains("warning") && !text.contains("invalid"), "llvm-mc rejects\n{text}");
        assert!(text.lines().any(|l| l.contains("exp mrt0") && l.contains("compr")), "{text}");
    }
}

/// A straight-line smooth pixel shader (W3's) compiles wave64 for gfx1036:
/// `S_WQM_B64` on EXEC, `V_INTERP_P1/P2`, and every word decodes. A shader
/// with control flow falls back to wave32, and vertex shaders stay wave32.
#[test]
fn smooth_pixel_shader_runs_wave64_on_gfx1036() {
    use atrium_gir::{Function, Input, Inst, Interp, Node, Op, Output, OutputKind, Scalar, Space, Stage, Ty};
    let mut f = Function {
        name: "smooth_col_fs".into(),
        stage: Stage::Fragment,
        inputs: vec![Input { location: 0, ty: Ty::V(Scalar::F32, 4), interp: Interp::Smooth }],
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
    let z = f.new_value(Ty::I32);
    let col = f.new_value(Ty::V(Scalar::F32, 4));
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(col), op: Op::Load(Space::Input(0), z) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![col]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    let o = Options { target: Target::Gfx1036, ps_wave64: true, ..Default::default() };
    let b = atrium_rdna4_compiler::compile_with(&f, &o).unwrap();
    assert!(b.wave64_safe, "a straight-line smooth PS is wave64 on gfx1036");
    let ops = decode("smooth wave64", &b.code);
    assert!(ops.iter().any(|o| *o == "S_WQM_B64"), "{ops:?}");
    assert!(!ops.iter().any(|o| *o == "S_WQM_B32"), "{ops:?}");
    assert_eq!(ops.iter().filter(|o| **o == "V_INTERP_P1_F32").count(), 4, "{ops:?}");
    if let Some(text) = llvm_mc(&b.code) {
        assert!(!text.contains("warning") && !text.contains("invalid"), "llvm-mc rejects\n{text}");
    }
    // Without the option it stays wave32.
    let w32 = atrium_rdna4_compiler::compile_with(&f, &Options { target: Target::Gfx1036, ..Default::default() }).unwrap();
    assert!(!w32.wave64_safe);
    assert!(decode("smooth wave32", &w32.code).iter().any(|o| *o == "S_WQM_B32"));
    // Ludus's scene shader: wave64 only if it is straight-line; either way
    // it compiles and decodes.
    if let Some(g) = gir("scene.frag") {
        let b = atrium_rdna4_compiler::compile_with(&g, &o).unwrap();
        let ops = decode("scene.frag wave64", &b.code);
        println!("scene.frag wave64: {}", b.wave64_safe);
        assert_eq!(b.wave64_safe, ops.iter().any(|o| *o == "S_WQM_B64"), "{ops:?}");
    }
    // A vertex shader is never wave64 here.
    if let Some(g) = gir("shadow.vert") {
        let b = vertex_fetch::compile_with(&g, &[attr(0, R32G32B32_SFLOAT, 0, 12)], &o).unwrap();
        assert!(!b.wave64_safe);
    }
}

/// An indexed read of an array that starts past the GFX10.3 global
/// offset range (12-bit signed) in its uniform block, and a divergent
/// fixed read out there: the offset goes into the address VGPR. GFX12's
/// 24-bit offsets take it as an immediate. Both must compile (gfx1036
/// refused it before), and llvm-mc's gfx1036 decoder must accept it.
#[test]
fn far_uniform_offsets_compile_for_gfx1036() {
    let bytes = std::fs::read(format!("{}/tests/shaders/far_uniform.frag.spv", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let m = atrium_spv_frontend::translate(&bytes).unwrap();
    let mut g = atrium_gir::build::build(&m, 0).unwrap();
    atrium_gir::passes::optimize(&mut g);
    let gfx12 = atrium_rdna4_compiler::compile_with(&g, &Options::default());
    assert!(gfx12.is_ok(), "gfx12: {gfx12:?}");
    let o = Options { target: Target::Gfx1036, ..Default::default() };
    let b = atrium_rdna4_compiler::compile_with(&g, &o).unwrap_or_else(|e| panic!("gfx1036: {e:?}"));
    let globals = decode("far_uniform.frag", &b.code).iter().filter(|o| o.starts_with("GLOBAL_LOAD")).count();
    assert!(globals > 0, "no global loads: the reads did not take the VMEM path this test is for");
    if let Some(text) = llvm_mc(&b.code) {
        assert!(!text.contains("warning") && !text.contains("invalid"), "llvm-mc gfx1036 rejects\n{text}");
        // map_from_rel starts at 12288 = 0x3000: added to the address, not an immediate offset.
        assert!(text.lines().any(|l| l.contains("v_add_nc_u32") && l.contains("0x3000")), "no v_add of 0x3000\n{text}");
    }
}
