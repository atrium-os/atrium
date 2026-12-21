//! RDNA2 (GFX10.3) tables: every base form round-trips, and known words
//! match what LLVM's assembler emits for gfx1036.

use atrium_rdna4_isa::{is_base_condition, RDNA2};

fn lcg(s: &mut u64) -> u64 {
    *s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    *s >> 11
}

#[test]
fn rdna2_tables_are_populated() {
    assert!(RDNA2.encodings.len() >= 30, "encodings: {}", RDNA2.encodings.len());
    assert!(RDNA2.instructions.len() >= 1000, "instructions: {}", RDNA2.instructions.len());
    assert!(RDNA2.instruction("GLOBAL_LOAD_DWORD").is_some());
    assert!(RDNA2.instruction("GLOBAL_LOAD_B32").is_none());
}

#[test]
fn rdna2_base_encodings_round_trip() {
    let mut seed = 0x5eed_u64;
    let (mut ok, mut skipped) = (0, Vec::new());
    for inst in RDNA2.instructions {
        for ie in inst.encodings.iter().filter(|e| is_base_condition(e.condition)) {
            let enc = &RDNA2.encodings[ie.encoding];
            // MIMG's base form depends on its NSA field (extra address
            // dwords); images are not used on RDNA2 yet.
            if (!enc.name.starts_with("ENC_") && enc.name != "VOP3_SDST_ENC") || enc.name == "ENC_MIMG" {
                continue;
            }
            for _ in 0..4 {
                let fields: Vec<(&str, u64)> = enc
                    .fields
                    .iter()
                    .filter(|f| f.name != "ENCODING" && f.name != "OP")
                    .filter(|f| {
                        let m = f.ranges.iter().fold(0u128, |m, &(o, c)| m | (((1u128 << c) - 1) << o));
                        m & enc.id_mask == 0
                    })
                    .map(|f| (f.name, lcg(&mut seed) & ((1u64 << f.width().min(63)) - 1)))
                    .collect();
                let words = match RDNA2.encode(inst.name, enc.name, "default", &fields) {
                    Ok(w) => w,
                    Err(e) => {
                        skipped.push(format!("{} {}: {:?}", inst.name, enc.name, e));
                        break;
                    }
                };
                let d = RDNA2.decode(&words).unwrap_or_else(|e| panic!("{} {}: decode {:?} of {:08x?}", inst.name, enc.name, e, words));
                assert_eq!(d.encoding, enc.name, "{}: {:08x?}", inst.name, words);
                let same_opcode = RDNA2.instructions.iter().any(|i| i.name == d.inst
                    && i.encodings.iter().any(|e| e.encoding == ie.encoding && e.opcode == ie.opcode));
                assert!(same_opcode, "{} decoded as {}", inst.name, d.inst);
                for (n, v) in &fields {
                    let got = d.fields.iter().find(|(m, _)| m == n).map(|x| x.1);
                    assert_eq!(got, Some(*v), "{} {} field {}", inst.name, enc.name, n);
                }
                ok += 1;
            }
        }
    }
    eprintln!("rdna2: round-tripped {ok} encodings; {} not encodable", skipped.len());
    assert!(skipped.is_empty(), "not encodable: {:#?}", &skipped[..skipped.len().min(20)]);
    assert!(ok > 3000);
}

/// Words checked with `llvm-mc -triple=amdgcn -mcpu=gfx1036` (stage 4's
/// hand-assembled write_42 and a few more).
#[test]
fn rdna2_known_encodings() {
    let e = |i: &str, enc: &str, f: &[(&str, u64)]| RDNA2.encode(i, enc, "default", f).unwrap();
    // v_lshlrev_b32_e32 v1, 2, v0
    assert_eq!(e("V_LSHLREV_B32", "ENC_VOP2", &[("VDST", 1), ("SRC0", 130), ("VSRC1", 0)]), vec![0x3402_0082]);
    // v_mov_b32_e32 v2, 42
    assert_eq!(e("V_MOV_B32", "ENC_VOP1", &[("VDST", 2), ("SRC0", 170)]), vec![0x7e04_02aa]);
    // global_store_dword v1, v2, s[0:1]
    assert_eq!(
        e("GLOBAL_STORE_DWORD", "ENC_FLAT_GLBL", &[("ADDR", 1), ("DATA", 2), ("SADDR", 0)]),
        vec![0xdc70_8000, 0x0000_0201]
    );
    // s_endpgm
    assert_eq!(e("S_ENDPGM", "ENC_SOPP", &[]), vec![0xbf81_0000]);
    let d = RDNA2.decode(&[0xbf81_0000]).unwrap();
    assert_eq!(d.inst, "S_ENDPGM");
}
