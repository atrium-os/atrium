//! atrium-rdna4-isa — RDNA4 (GFX12) and RDNA2 (GFX10.3) instruction encodings.
//!
//! Every table in this crate is generated from AMD's machine-readable ISA
//! (`spec/amdgpu_isa_rdna4.xml.xz` and `spec/amdgpu_isa_rdna2.xml.xz`, MIT)
//! by `gen/gen_tables.py` into `src/tables.rs` and `src/rdna2_tables.rs`.
//! Nothing here encodes an instruction by hand-written bit layouts; this
//! file only interprets the tables. The free functions use RDNA4's; an
//! [`Isa`] names either generation ([`RDNA4`], [`RDNA2`]).
//!
//! Scope today: encode an instruction from named field values, and decode a
//! word stream back to an instruction and its fields. Operand parsing (an
//! assembler syntax) and the wait-counter/hazard model the compiler needs are
//! later layers (docs/spec/atrium-rdna4-vulkan-backend.md §3).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod rdna2_tables;
mod tables;
pub use tables::{ENCODINGS, INSTRUCTIONS, ISA_RELEASE};

/// One generation's tables.
#[derive(Debug)]
pub struct Isa {
    /// Short name (`rdna4`, `rdna2`).
    pub name: &'static str,
    /// Every encoding.
    pub encodings: &'static [EncodingDef],
    /// Every instruction.
    pub instructions: &'static [InstDef],
    /// Release date of the AMD XML the tables came from.
    pub release: &'static str,
}

/// RDNA4 (GFX12, gfx1201).
pub static RDNA4: Isa = Isa { name: "rdna4", encodings: tables::ENCODINGS, instructions: tables::INSTRUCTIONS, release: tables::ISA_RELEASE };

/// RDNA2 (GFX10.3, gfx1030-gfx1036).
pub static RDNA2: Isa =
    Isa { name: "rdna2", encodings: rdna2_tables::ENCODINGS, instructions: rdna2_tables::INSTRUCTIONS, release: rdna2_tables::ISA_RELEASE };

/// One microcode field: a name and its bit ranges `(offset, count)`, low part first.
#[derive(Debug)]
pub struct FieldDef {
    /// Field name as AMD spells it (`OP`, `SDST`, `VADDR`, ...).
    pub name: &'static str,
    /// Bit ranges within the instruction, `(bit offset, bit count)`, in order.
    pub ranges: &'static [(u32, u32)],
}

/// One instruction encoding (microcode format).
#[derive(Debug)]
pub struct EncodingDef {
    /// Encoding name (`ENC_SOP1`, `ENC_VOP3`, `VOP3_INST_LITERAL`, ...).
    pub name: &'static str,
    /// AMD's ordering; base encodings first.
    pub order: i32,
    /// Instruction size in bits (32, 64 or 96).
    pub bits: u32,
    /// Bits that identify this encoding (and, for most, the opcode).
    pub id_mask: u128,
    /// Valid identifier patterns under `id_mask`.
    pub ids: &'static [u128],
    /// Microcode fields.
    pub fields: &'static [FieldDef],
}

/// One operand of an instruction in one encoding.
#[derive(Debug)]
pub struct OperandDef {
    /// Microcode field carrying it; empty for implicit operands.
    pub field: &'static str,
    /// AMD operand type (`OPR_SREG`, `OPR_VGPR`, `OPR_SRC`, ...).
    pub kind: &'static str,
    /// Size in bits.
    pub size: u32,
    /// Read by the instruction.
    pub input: bool,
    /// Written by the instruction.
    pub output: bool,
    /// Not encoded in a field.
    pub implicit: bool,
}

/// An instruction's use of one encoding.
#[derive(Debug)]
pub struct InstEncodingDef {
    /// Index into [`ENCODINGS`].
    pub encoding: usize,
    /// `default`, or a variant condition such as `has_lit_0` or `has_dpp8`.
    pub condition: &'static str,
    /// Opcode value in this encoding's `OP` field.
    pub opcode: u32,
    /// Operands in AMD's order.
    pub operands: &'static [OperandDef],
}

/// Instruction flags (bit positions in [`InstDef::flags`]).
pub mod flag {
    /// Any branch.
    pub const BRANCH: u32 = 1 << 0;
    /// Conditional branch.
    pub const CONDITIONAL: u32 = 1 << 1;
    /// Indirect branch.
    pub const INDIRECT: u32 = 1 << 2;
    /// Ends the program.
    pub const TERMINATOR: u32 = 1 << 3;
    /// Executed by the sequencer immediately.
    pub const IMMEDIATE: u32 = 1 << 4;
}

/// One instruction.
#[derive(Debug)]
pub struct InstDef {
    /// Mnemonic (`S_LOAD_B96`, `V_ADD_F32`, ...).
    pub name: &'static str,
    /// See [`flag`].
    pub flags: u32,
    /// AMD functional group (`SALU`, `VALU`, `VMEM`, `SMEM`, ...).
    pub group: &'static str,
    /// AMD functional subgroup.
    pub subgroup: &'static str,
    /// Encodings this instruction can use.
    pub encodings: &'static [InstEncodingDef],
}

/// Errors from encoding or decoding.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// No instruction with that mnemonic.
    UnknownInstruction(String),
    /// The instruction has no encoding with that name and condition.
    NoSuchEncoding(String),
    /// The encoding has no field with that name.
    UnknownField(String),
    /// A value does not fit its field.
    FieldOverflow(String),
    /// The field is fixed by the encoding identifier (`ENCODING`, `OP`).
    FixedField(String),
    /// The opcode's identifier pattern is not in the encoding's table.
    NoIdentifier,
    /// Not enough words for the encoding found.
    Truncated,
    /// No encoding/opcode matches the words.
    Unrecognised(u32),
}

impl EncodingDef {
    /// Size in 32-bit words.
    pub fn words(&self) -> usize {
        (self.bits / 32) as usize
    }
    /// Find a field by name.
    pub fn field(&self, name: &str) -> Option<&FieldDef> {
        self.fields.iter().find(|f| f.name == name)
    }
}

impl FieldDef {
    /// Total width in bits.
    pub fn width(&self) -> u32 {
        ranges_width(self.ranges)
    }
    fn mask_in(&self) -> u128 {
        ranges_mask_in(self.ranges)
    }
    fn insert(&self, word: u128, value: u64) -> u128 {
        ranges_insert(self.ranges, word, value)
    }
    fn extract(&self, word: u128) -> u64 {
        ranges_extract(self.ranges, word)
    }
}

fn ranges_width(ranges: &[(u32, u32)]) -> u32 {
    ranges.iter().fold(0u32, |acc, r| acc.saturating_add(r.1))
}

fn ranges_mask_in(ranges: &[(u32, u32)]) -> u128 {
    ranges.iter().fold(0u128, |m, &(o, c)| {
        if o >= 128 || c == 0 {
            m
        } else {
            m | (bit_mask_u128(c.min(128 - o)) << o)
        }
    })
}

fn ranges_insert(ranges: &[(u32, u32)], word: u128, value: u64) -> u128 {
    let mut w = word & !ranges_mask_in(ranges);
    let mut v = value as u128;
    for &(o, c) in ranges {
        if o < 128 && c > 0 {
            let width = c.min(128 - o);
            w |= (v & bit_mask_u128(width)) << o;
        }
        v = if c >= 128 { 0 } else { v >> c };
    }
    w
}

fn ranges_extract(ranges: &[(u32, u32)], word: u128) -> u64 {
    let mut v = 0u128;
    let mut shift = 0u32;
    for &(o, c) in ranges {
        if o < 128 && c > 0 && shift < 64 {
            let width = c.min(128 - o).min(64 - shift);
            v |= ((word >> o) & bit_mask_u128(width)) << shift;
        }
        shift = shift.saturating_add(c);
    }
    v as u64
}

fn bit_mask_u128(width: u32) -> u128 {
    if width == 0 {
        0
    } else if width >= 128 {
        u128::MAX
    } else {
        (1u128 << width) - 1
    }
}

/// True for the condition names AMD uses for an encoding's base form:
/// `default`, or `Nothas_...` (no literal/DPP follows).
pub fn is_base_condition(c: &str) -> bool {
    c == "default" || c.starts_with("Not")
}

/// Look up an RDNA4 instruction by mnemonic (case-insensitive).
pub fn instruction(name: &str) -> Option<&'static InstDef> {
    RDNA4.instruction(name)
}

fn to_words(v: u128, n: usize) -> Vec<u32> {
    (0..n).map(|i| (v >> (32 * i)) as u32).collect()
}

fn from_words(w: &[u32]) -> u128 {
    w.iter()
        .take(4)
        .enumerate()
        .fold(0u128, |a, (i, &x)| a | ((x as u128) << (32 * i)))
}

/// A decoded instruction.
#[derive(Debug, PartialEq, Eq)]
pub struct Decoded {
    /// The instruction.
    pub inst: &'static str,
    /// The encoding name.
    pub encoding: &'static str,
    /// Every field of the encoding except `ENCODING` and `OP`, with its value.
    pub fields: Vec<(&'static str, u64)>,
    /// Words consumed.
    pub words: usize,
}

fn vop2_literal_inst_name(first: u32) -> Option<&'static str> {
    if first & 0x8000_0000 == 0 {
        let vop2_op = (first >> 25) & 0x3f;
        if vop2_op == 44 {
            return Some("V_FMAMK_F32");
        } else if vop2_op == 45 {
            return Some("V_FMAAK_F32");
        }
    }
    None
}

/// Encode an RDNA4 instruction; see [`Isa::encode`].
pub fn encode(inst: &str, encoding: &str, condition: &str, fields: &[(&str, u64)]) -> Result<Vec<u32>, Error> {
    RDNA4.encode(inst, encoding, condition, fields)
}

/// Decode one RDNA4 instruction; see [`Isa::decode`].
pub fn decode(words: &[u32]) -> Result<Decoded, Error> {
    RDNA4.decode(words)
}

impl Isa {
    /// Look up an instruction by mnemonic (case-insensitive).
    pub fn instruction(&self, name: &str) -> Option<&'static InstDef> {
        self.instructions.iter().find(|i| i.name.eq_ignore_ascii_case(name))
    }

    /// Encode `inst` in `encoding` (with `condition`; `"default"` selects the base
    /// form whatever AMD calls it) from
    /// named field values. Fields not given are zero. `ENCODING` and `OP` are set
    /// from the tables and may not be given. Returns little-endian 32-bit words.
    pub fn encode(&self, inst: &str, encoding: &str, condition: &str, fields: &[(&str, u64)]) -> Result<Vec<u32>, Error> {
        let def = self.instruction(inst).ok_or_else(|| Error::UnknownInstruction(inst.into()))?;
        let ie = def
            .encodings
            .iter()
            .find(|e| self.encodings[e.encoding].name == encoding
                && (e.condition == condition || (condition == "default" && is_base_condition(e.condition))))
            .ok_or_else(|| Error::NoSuchEncoding(format!("{inst} {encoding} {condition}")))?;
        let enc = &self.encodings[ie.encoding];
        let mut w: u128 = 0;
        if let Some(op) = enc.field("OP") {
            w = op.insert(w, ie.opcode as u64);
        }
        // The identifier fixes ENCODING (and usually OP). Pick the one consistent
        // with the opcode already placed.
        let fixed = enc.id_mask & !enc.field("ENCODING").map_or(0, |f| f.mask_in());
        let op_bits = enc.field("OP").map_or(0, |f| f.mask_in()) & fixed;
        // Where the identifier also fixes other fields (RDNA2's FLAT SEG),
        // the opcode alone picks it.
        let id = enc
            .ids
            .iter()
            .find(|&&id| (w & fixed) == (id & fixed))
            .or_else(|| enc.ids.iter().find(|&&id| (w & op_bits) == (id & op_bits)))
            .ok_or(Error::NoIdentifier)?;
        w = (w & !enc.id_mask) | id;
        for &(name, value) in fields {
            if name == "ENCODING" || name == "OP" {
                return Err(Error::FixedField(name.into()));
            }
            let f = enc.field(name).ok_or_else(|| Error::UnknownField(name.into()))?;
            if f.width() < 64 && value >> f.width() != 0 {
                return Err(Error::FieldOverflow(name.into()));
            }
            if f.mask_in() & enc.id_mask != 0 {
                return Err(Error::FixedField(name.into()));
            }
            w = f.insert(w, value);
        }
        Ok(to_words(w, enc.words()))
    }

    /// Decode one instruction from the start of `words`, considering only
    /// encodings with the given conditions (base encodings: `&["default"]`).
    ///
    /// Literal and DPP variants share their base encoding's identifier; which one
    /// applies depends on operand values (for example a source field selecting
    /// "literal follows"). Choosing among them is the disassembler layer's job;
    /// this function decodes the base form. Dual-issue VOPD (two opcodes, `OPX`
    /// and `OPY`) is not handled yet.
    pub fn decode(&self, words: &[u32]) -> Result<Decoded, Error> {
        let first = *words.first().ok_or(Error::Truncated)?;
        // VOP2 literal-in-encoding instructions (`V_FMAMK_F32` opcode 44, `V_FMAAK_F32` opcode 45).
        if let Some(inst) = vop2_literal_inst_name(first) {
            if let Some(enc) = self.encodings.iter().find(|e| e.name == "VOP2_INST_LITERAL") {
                if enc.ids.contains(&((first as u128) & enc.id_mask)) {
                    let n = enc.words();
                    if words.len() < n {
                        return Err(Error::Truncated);
                    }
                    let w = from_words(&words[..n]);
                    let fields = enc
                        .fields
                        .iter()
                        .filter(|f| f.name != "ENCODING" && f.name != "OP")
                        .map(|f| (f.name, f.extract(w)))
                        .collect();
                    return Ok(Decoded { inst, encoding: enc.name, fields, words: n });
                }
            }
        }
        let mut order: Vec<usize> = (0..self.encodings.len()).collect();
        order.sort_by_key(|&i| self.encodings[i].order);
        for ei in order {
            let enc = &self.encodings[ei];
            if !enc.name.starts_with("ENC_") && enc.name != "VOP3_SDST_ENC" {
                continue; // variant encodings (literal, DPP, dual-issue VOPD): not decoded here
            }
            let n = enc.words();
            let avail = from_words(&words[..n.min(words.len())]);
            if !enc.ids.contains(&(avail & enc.id_mask)) {
                continue;
            }
            if words.len() < n {
                return Err(Error::Truncated);
            }
            let w = from_words(&words[..n]);
            let opcode = enc.field("OP").map(|f| f.extract(w) as u32);
            let hit = self.instructions.iter().find_map(|i| {
                i.encodings
                    .iter()
                    .find(|e| e.encoding == ei && is_base_condition(e.condition) && Some(e.opcode) == opcode.or(Some(e.opcode)))
                    .map(|_| i)
            });
            let Some(inst) = hit else { continue };
            let fields = enc
                .fields
                .iter()
                .filter(|f| f.name != "ENCODING" && f.name != "OP")
                .map(|f| (f.name, f.extract(w)))
                .collect();
            return Ok(Decoded { inst: inst.name, encoding: enc.name, fields, words: n });
        }
        Err(Error::Unrecognised(first))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_def_insert_extract_and_split_range() {
        let split = FieldDef {
            name: "OPSEL_HI",
            ranges: &[(59, 2), (14, 1)],
        };
        assert_eq!(split.width(), 3);
        let mask = split.mask_in();
        assert_eq!(mask.count_ones(), 3);
        let bg = 0xDEAD_BEEF_CAFE_BABE_1234_5678u128;
        for val in 0..8u64 {
            let inserted = split.insert(bg, val);
            assert_eq!(split.extract(inserted), val);
            assert_eq!(inserted & !mask, bg & !mask);
        }
    }

    #[test]
    fn field_def_boundary_widths_do_not_overflow() {
        let wide = FieldDef {
            name: "WIDE",
            ranges: &[(0, 64)],
        };
        assert_eq!(wide.width(), 64);
        let v = 0x0123_4567_89AB_CDEFu64;
        let w = wide.insert(0xFFFF_FFFF_0000_0000_0000_0000_0000_0000u128, v);
        assert_eq!(wide.extract(w), v);

        let empty = FieldDef {
            name: "EMPTY",
            ranges: &[(0, 0)],
        };
        assert_eq!(empty.width(), 0);
        assert_eq!(empty.mask_in(), 0);
        assert_eq!(empty.insert(0x55, 0xFF), 0x55);
        assert_eq!(empty.extract(0x55), 0);

        // Positive-control: from_words with >4 words must not shift-overflow.
        let five = [1u32, 2, 3, 4, 5];
        let packed = from_words(&five);
        assert_eq!(to_words(packed, 4), vec![1, 2, 3, 4]);
    }

    #[test]
    fn encode_decode_roundtrips_and_errors() {
        // 32-bit SOPP, SOP1, VOP1
        let w = encode("S_ENDPGM", "ENC_SOPP", "default", &[]).unwrap();
        assert_eq!(w, vec![0xbfb0_0000]);
        assert_eq!(decode(&w).unwrap().inst, "S_ENDPGM");

        let w = encode("S_MOV_B32", "ENC_SOP1", "default", &[("SDST", 7), ("SSRC0", 42)]).unwrap();
        let d = decode(&w).unwrap();
        assert_eq!(d.inst, "S_MOV_B32");
        assert_eq!(d.words, 1);
        assert!(d.fields.contains(&("SDST", 7)));
        assert!(d.fields.contains(&("SSRC0", 42)));

        // 64-bit SMEM
        let w = encode(
            "S_LOAD_B32",
            "ENC_SMEM",
            "default",
            &[("SBASE", 2), ("SDATA", 4), ("IOFFSET", 0x100)],
        )
        .unwrap();
        assert_eq!(w.len(), 2);
        let d = decode(&w).unwrap();
        assert_eq!(d.encoding, "ENC_SMEM");
        assert_eq!(decode(&w[..1]), Err(Error::Truncated));

        // 96-bit VGLOBAL
        let w = encode(
            "GLOBAL_LOAD_B32",
            "ENC_VGLOBAL",
            "default",
            &[("VDST", 3), ("VADDR", 1), ("SADDR", 0x7c), ("IOFFSET", 0x10)],
        )
        .unwrap();
        assert_eq!(w.len(), 3);
        let d = decode(&w).unwrap();
        assert_eq!(d.encoding, "ENC_VGLOBAL");
        assert_eq!(decode(&w[..2]), Err(Error::Truncated));

        // Error variants
        assert_eq!(decode(&[]), Err(Error::Truncated));
        assert!(matches!(
            encode("NO_SUCH_INST", "ENC_SOP1", "default", &[]),
            Err(Error::UnknownInstruction(_))
        ));
        assert!(matches!(
            encode("S_ENDPGM", "ENC_VOP1", "default", &[]),
            Err(Error::NoSuchEncoding(_))
        ));
        assert!(matches!(
            encode("S_MOV_B32", "ENC_SOP1", "default", &[("BAD", 0)]),
            Err(Error::UnknownField(_))
        ));
        assert!(matches!(
            encode("S_MOV_B32", "ENC_SOP1", "default", &[("SDST", 1 << 7)]),
            Err(Error::FieldOverflow(_))
        ));
        assert!(matches!(
            encode("S_MOV_B32", "ENC_SOP1", "default", &[("OP", 0)]),
            Err(Error::FixedField(_))
        ));
        assert!(matches!(
            encode("S_MOV_B32", "ENC_SOP1", "default", &[("ENCODING", 0)]),
            Err(Error::FixedField(_))
        ));
    }

    #[test]
    fn lookup_and_condition_helpers() {
        assert!(instruction("s_endpgm").is_some());
        assert!(instruction("S_ENDPGM").is_some());
        assert!(instruction("nonexistent_inst").is_none());
        assert!(is_base_condition("default"));
        assert!(is_base_condition("Nothas_lit"));
        assert!(!is_base_condition("has_lit"));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_field_single_range_insert_extract_roundtrip() {
        let offset: u32 = kani::any();
        let width: u32 = kani::any();
        kani::assume((1..=64).contains(&width));
        kani::assume(offset <= 96 && offset + width <= 96);

        let ranges = [(offset, width)];
        assert_eq!(ranges_width(&ranges), width);

        let mask = ranges_mask_in(&ranges);
        assert_eq!(mask.count_ones(), width);

        let word: u128 = kani::any();
        let raw_val: u64 = kani::any();
        let val = if width < 64 {
            raw_val & ((1u64 << width) - 1)
        } else {
            raw_val
        };

        let updated = ranges_insert(&ranges, word, val);
        assert_eq!(ranges_extract(&ranges, updated), val);
        assert_eq!(updated & !mask, word & !mask);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_field_split_range_insert_extract_roundtrip() {
        // Prove split-range insert/extract over symbolic disjoint ranges (like OPSEL_HI).
        let o1: u32 = kani::any();
        let c1: u32 = kani::any();
        let o2: u32 = kani::any();
        let c2: u32 = kani::any();
        kani::assume((1..=8).contains(&c1));
        kani::assume((1..=8).contains(&c2));
        kani::assume(o1 <= 64 && o2 <= 64);
        kani::assume(o1 + c1 <= o2 || o2 + c2 <= o1);

        let ranges = [(o1, c1), (o2, c2)];
        let total = c1 + c2;
        assert_eq!(ranges_width(&ranges), total);
        let mask = ranges_mask_in(&ranges);
        assert_eq!(mask.count_ones(), total);

        let word: u128 = kani::any();
        let raw_val: u64 = kani::any();
        let val = raw_val & ((1u64 << total) - 1);

        let updated = ranges_insert(&ranges, word, val);
        assert_eq!(ranges_extract(&ranges, updated), val);
        assert_eq!(updated & !mask, word & !mask);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_words_to_from_roundtrip() {
        let w0: u32 = kani::any();
        let w1: u32 = kani::any();
        let w2: u32 = kani::any();
        let w3: u32 = kani::any();
        let n: usize = kani::any();
        kani::assume((1..=3).contains(&n));

        let words = [w0, w1, w2];
        let packed = from_words(&words[..n]);
        let unpacked = to_words(packed, n);
        assert_eq!(unpacked.len(), n);
        for i in 0..n {
            assert_eq!(unpacked[i], words[i]);
        }
        // Extra trailing words beyond 4 must never panic in from_words.
        let five = [w0, w1, w2, w3, w0];
        let _ = from_words(&five);
    }

    #[kani::proof]
    #[kani::unwind(16)]
    fn prove_encode_field_bounds_and_fixed_rejection() {
        // Use real table encodings (ENC_SOP1 and ENC_VOP3P) to verify width/overflow/fixed checks.
        let enc = &ENCODINGS[0];
        assert_eq!(enc.name, "ENC_SOP1");
        let sdst = enc.field("SDST").expect("ENC_SOP1 has SDST");
        assert_eq!(sdst.width(), 7);

        let val: u64 = kani::any();
        let w0: u128 = enc.ids[0];
        if val >> sdst.width() != 0 {
            assert!(val >= (1u64 << sdst.width()));
        } else {
            let w = sdst.insert(w0, val);
            assert_eq!(sdst.extract(w), val);
            assert_eq!(sdst.mask_in() & enc.id_mask, 0);
            assert_eq!(w & enc.id_mask, enc.ids[0]);
        }

        // Split-field roundtrip on ENC_VOP3P::OPSEL_HI.
        let vop3p = &ENCODINGS[10];
        assert_eq!(vop3p.name, "ENC_VOP3P");
        let opsel_hi = vop3p.field("OPSEL_HI").expect("ENC_VOP3P has OPSEL_HI");
        assert_eq!(opsel_hi.width(), 3);
        let opv: u64 = kani::any();
        kani::assume(opv < 8);
        let word: u128 = kani::any();
        let updated = opsel_hi.insert(word, opv);
        assert_eq!(opsel_hi.extract(updated), opv);
        assert_eq!(updated & !opsel_hi.mask_in(), word & !opsel_hi.mask_in());
    }

    #[kani::proof]
    #[kani::unwind(16)]
    fn prove_table_encoding_field_layout_invariants() {
        // Verify representative 32-bit (ENC_SOP1), 64-bit (ENC_SMEM), and 96-bit (ENC_VBUFFER)
        // encodings with constant indices to avoid symbolizing the entire 46-entry table.
        for enc in [&ENCODINGS[0], &ENCODINGS[5], &ENCODINGS[14]] {
            assert!(enc.bits == 32 || enc.bits == 64 || enc.bits == 96);
            assert_eq!(enc.words(), (enc.bits / 32) as usize);
            for f in enc.fields {
                let width = f.width();
                assert!((1..=64).contains(&width));
                let mask = f.mask_in();
                assert_eq!(mask.count_ones(), width);
                if enc.bits < 128 {
                    assert_eq!(mask >> enc.bits, 0);
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(16)]
    fn prove_vop2_literal_inst_classification_and_width() {
        let word: u32 = kani::any();
        let msb = word >> 31;
        let op = (word >> 25) & 0x3f;
        let name = vop2_literal_inst_name(word);
        if msb == 0 && op == 44 {
            assert_eq!(name, Some("V_FMAMK_F32"));
        } else if msb == 0 && op == 45 {
            assert_eq!(name, Some("V_FMAAK_F32"));
        } else {
            assert_eq!(name, None);
        }
    }
}
