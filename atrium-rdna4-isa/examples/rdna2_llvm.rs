//! Print every RDNA2 base-form instruction, encoded with its free fields
//! zero (FLAT's SADDR `off`), as `name<TAB>bytes` lines, for a cross-check against
//! `llvm-mc --disassemble -mcpu=gfx1036` (gen/rdna2_llvm_check.sh).
use atrium_rdna4_isa::{is_base_condition, RDNA2};

fn main() {
    for inst in RDNA2.instructions {
        for ie in inst.encodings.iter().filter(|e| is_base_condition(e.condition)) {
            let enc = &RDNA2.encodings[ie.encoding];
            if !enc.name.starts_with("ENC_") || enc.name == "ENC_MIMG" {
                continue;
            }
            // Plain FLAT has no SGPR base: SADDR must be `off` (0x7d).
            let f: &[(&str, u64)] = if enc.name == "ENC_FLAT" { &[("SADDR", 0x7d)] } else { &[] };
            if let Ok(w) = RDNA2.encode(inst.name, enc.name, "default", f) {
                let bytes: Vec<String> = w.iter().flat_map(|x| x.to_le_bytes()).map(|b| format!("0x{b:02x}")).collect();
                println!("{}\t{}\t{}", inst.name, enc.name, bytes.join(" "));
            }
        }
    }
}
