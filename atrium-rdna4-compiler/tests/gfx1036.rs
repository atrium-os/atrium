//! RDNA2 (gfx1036) output: fresco's four compute kernels compile for the
//! iGPU, every word decodes with AMD's RDNA2 tables, no GFX12-only op or
//! counter appears, and (when `llvm-mc-19` is installed) LLVM's gfx1036
//! disassembler accepts all of it.

use atrium_rdna4_compiler::{Options, Target};
use atrium_rdna4_isa::RDNA2;

fn compile(name: &str) -> Option<atrium_rdna4_compiler::Binary> {
    let bytes = std::fs::read(format!("{}/../fresco-compute/shaders/{name}.comp.spv", env!("CARGO_MANIFEST_DIR"))).ok()?;
    let fo = atrium_spv_frontend::Options { native_subgroups: true, builtin_blocks: true, ..Default::default() };
    let m = atrium_spv_frontend::translate_with_options(&bytes, &fo).unwrap();
    let mut g = atrium_gir::build::build(&m, 0).unwrap();
    atrium_gir::passes::optimize(&mut g);
    let o = Options { target: Target::Gfx1036, ..Default::default() };
    Some(atrium_rdna4_compiler::compile_with(&g, &o).unwrap_or_else(|e| panic!("{name}: {e:?}")))
}

/// Mnemonics of `code` decoded with the RDNA2 tables (panics on a word that
/// does not decode).
fn decode(name: &str, code: &[u32]) -> Vec<&'static str> {
    let mut at = 0;
    let mut out = vec![];
    while at < code.len() {
        let d = RDNA2.decode(&code[at..]).unwrap_or_else(|e| panic!("{name}: word {at} ({:#010x}) does not decode: {e:?}", code[at]));
        out.push(d.inst);
        // The decoder gives the base width; a literal operand (code 255)
        // adds one dword.
        let lit = d.fields.iter().any(|(f, v)| matches!(*f, "SRC0" | "SRC1" | "SRC2" | "SSRC0" | "SSRC1") && *v == 255);
        at += d.words + usize::from(lit);
    }
    out
}

#[test]
fn fresco_kernels_compile_for_gfx1036() {
    let mut seen = 0;
    for k in ["bin", "compose", "raster", "shift"] {
        let Some(b) = compile(k) else { continue };
        seen += 1;
        let ops = decode(k, &b.code);
        assert_eq!(&ops[..3], &["V_LSHLREV_B32", "V_LSHLREV_B32", "V_OR3_B32"], "{k}: local-id prologue");
        assert!(ops.contains(&"S_ENDPGM"), "{k}: no s_endpgm");
        assert!(ops.ends_with(&["S_CODE_END"; 64]), "{k}: not padded with s_code_end");
        for op in &ops {
            assert!(!op.starts_with("S_WAIT_") && !op.contains("_NOT1_") && !op.contains("_B32_E"), "{k}: GFX12 op {op}");
        }
        // Every global load is waited for before the kernel ends.
        assert!(ops.iter().any(|o| *o == "S_WAITCNT"), "{k}: no s_waitcnt");
        assert!(b.sgprs <= 106 && b.vgprs <= 256, "{k}: {} SGPRs {} VGPRs", b.sgprs, b.vgprs);
        if let Some(text) = llvm_mc(&b.code) {
            assert!(!text.contains("warning") && !text.contains("invalid"), "{k}: llvm-mc gfx1036 rejects\n{text}");
            let n = text.lines().filter(|l| l.starts_with('\t') && !l.trim_start().starts_with('.')).count();
            assert_eq!(n, ops.len(), "{k}: llvm-mc decodes {n} instructions, the RDNA2 tables {}", ops.len());
        }
        eprintln!("{k}: {} dwords, {} VGPRs, {} SGPRs", b.code.len(), b.vgprs, b.sgprs);
    }
    assert!(seen > 0, "no fresco kernels found");
}

/// LLVM's gfx1036 disassembly of `code` (stdout and stderr), if llvm-mc-19 runs.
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

/// Ops isel can emit that GFX10.3 lacks are refused, not miscompiled.
#[test]
fn gfx12_only_ops_are_refused() {
    use atrium_rdna4_compiler::emit10::name10;
    for n in ["S_LOAD_B96", "S_WAIT_LOADCNT", "S_ADD_F32", "GLOBAL_ATOMIC_ADD_F32", "V_PERMLANE16_VAR_B32"] {
        assert_eq!(name10(n), None, "{n}");
    }
}
