//! Instruction emission on top of `atrium-rdna4-isa`: operand codes, inline
//! constants, literals and branch fixups.

use atrium_rdna4_isa::{encode, instruction, is_base_condition, ENCODINGS};

/// Source-operand code of `exec_lo`.
pub const EXEC_LO: u16 = 126;
/// Source-operand code of `null`.
pub const NULL: u16 = 124;
/// Source-operand code that means "a 32-bit literal follows".
pub const LITERAL: u16 = 255;

/// Source-operand code of VGPR `n`.
pub fn v(n: u8) -> u16 {
    256 + n as u16
}

#[inline]
pub(crate) fn checked_branch_simm16(at: usize, target: usize, len: usize) -> Result<u16, &'static str> {
    if at >= len {
        return Err("branch site out of bounds");
    }
    let off = (target as i128) - (at as i128 + 1);
    if !(-32768..32768).contains(&off) {
        return Err("branch out of range");
    }
    Ok((off as i16) as u16)
}

#[inline]
pub(crate) fn checked_ds_offset(base_off: u16, delta: u32) -> Option<u16> {
    u32::from(base_off).checked_add(delta).and_then(|s| u16::try_from(s).ok())
}

/// The inline-constant operand code for `bits`, if one exists.
pub fn inline_const(bits: u32) -> Option<u16> {
    let i = bits as i32;
    if (0..=64).contains(&i) {
        return Some(128 + i as u16);
    }
    if (-16..=-1).contains(&i) {
        return Some((192 - i) as u16);
    }
    let f = f32::from_bits(bits);
    let table = [(0.5, 240), (-0.5, 241), (1.0, 242), (-1.0, 243), (2.0, 244), (-2.0, 245), (4.0, 246), (-4.0, 247)];
    table.iter().find(|(x, _)| *x == f && bits != 0x8000_0000).map(|&(_, c)| c)
}

/// A machine-code buffer.
#[derive(Default)]
pub struct Asm {
    /// The code, in dwords.
    pub words: Vec<u32>,
}

/// Find the base (non-literal, non-DPP) condition for `inst` in `enc`.
fn condition(inst: &str, enc: &str) -> &'static str {
    let def = instruction(inst).unwrap_or_else(|| panic!("unknown instruction {inst}"));
    def.encodings
        .iter()
        .find(|e| ENCODINGS[e.encoding].name == enc && is_base_condition(e.condition))
        .unwrap_or_else(|| panic!("{inst} has no base {enc} form"))
        .condition
}

impl Asm {
    /// Current position in dwords.
    pub fn pos(&self) -> usize {
        self.words.len()
    }

    /// Emit one instruction. Panics on an encoding error: the lowering only
    /// produces fields it knows to be in range.
    pub fn emit(&mut self, inst: &str, enc: &str, fields: &[(&str, u64)]) {
        let w = encode(inst, enc, condition(inst, enc), fields)
            .unwrap_or_else(|e| panic!("encode {inst} {enc} {fields:?}: {e:?}"));
        self.words.extend(w);
    }

    /// Emit one instruction in a non-base form of its encoding (`cond`, e.g.
    /// "has_dpp16").
    pub fn emit_cond(&mut self, inst: &str, enc: &str, cond: &str, fields: &[(&str, u64)]) {
        let w = encode(inst, enc, cond, fields).unwrap_or_else(|e| panic!("encode {inst} {enc} {cond} {fields:?}: {e:?}"));
        self.words.extend(w);
    }

    /// `v_mov_b32 vdst, literal` (VOP1 with a trailing literal).
    pub fn v_mov_lit(&mut self, vdst: u8, bits: u32) {
        match inline_const(bits) {
            Some(c) => self.emit("V_MOV_B32", "ENC_VOP1", &[("VDST", vdst as u64), ("SRC0", c as u64)]),
            None => {
                self.emit("V_MOV_B32", "ENC_VOP1", &[("VDST", vdst as u64), ("SRC0", LITERAL as u64)]);
                self.words.push(bits);
            }
        }
    }

    /// VOP3 with up to three sources (VOP1/VOP2/VOP3/VOPC opcodes alike).
    pub fn vop3(&mut self, inst: &str, vdst: u64, srcs: &[u16]) {
        let names = ["SRC0", "SRC1", "SRC2"];
        let mut f: Vec<(&str, u64)> = vec![("VDST", vdst)];
        for (i, s) in srcs.iter().enumerate() {
            f.push((names[i], *s as u64));
        }
        self.emit(inst, "ENC_VOP3", &f);
    }

    /// SOP2 `sdst = op(s0, s1)`.
    pub fn sop2(&mut self, inst: &str, sdst: u16, s0: u16, s1: u16) {
        self.emit(inst, "ENC_SOP2", &[("SDST", sdst as u64), ("SSRC0", s0 as u64), ("SSRC1", s1 as u64)]);
    }

    /// SOP1 `sdst = op(s0)`.
    pub fn sop1(&mut self, inst: &str, sdst: u16, s0: u16) {
        self.emit(inst, "ENC_SOP1", &[("SDST", sdst as u64), ("SSRC0", s0 as u64)]);
    }

    /// SOPC `scc = cmp(s0, s1)`.
    pub fn sopc(&mut self, inst: &str, s0: u16, s1: u16) {
        self.emit(inst, "ENC_SOPC", &[("SSRC0", s0 as u64), ("SSRC1", s1 as u64)]);
    }

    /// SOPP with an immediate.
    pub fn sopp(&mut self, inst: &str, simm16: u16) {
        self.emit(inst, "ENC_SOPP", &[("SIMM16", simm16 as u64)]);
    }

    /// Emit a SOPP branch with a zero offset; returns its position for
    /// [`Asm::patch_branch`].
    pub fn branch(&mut self, inst: &str) -> usize {
        let p = self.pos();
        self.sopp(inst, 0);
        p
    }

    /// Point the branch at `at` to dword position `target`.
    pub fn patch_branch(&mut self, at: usize, target: usize) -> Result<(), &'static str> {
        let simm = checked_branch_simm16(at, target, self.words.len())?;
        self.words[at] = (self.words[at] & 0xffff_0000) | (simm as u32);
        Ok(())
    }
}

#[cfg(test)]
mod w18_tests {
    use super::*;

    #[test]
    fn branch_and_ds_offset_reject_oob_and_overflow() {
        let mut a = Asm::default();
        assert!(a.patch_branch(0, 0).is_err());
        a.words.push(0);
        assert!(a.patch_branch(0, usize::MAX).is_err());
        assert_eq!(a.patch_branch(0, 1), Ok(()));
        assert_eq!(checked_ds_offset(1, u32::MAX), None);
        assert_eq!(checked_ds_offset(65535, 1), None);
        assert_eq!(checked_ds_offset(16, 32), Some(48));
        assert_eq!(inline_const(0x8000_0000), None);
        assert_eq!(inline_const(1.0f32.to_bits()), Some(242));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn checked_branch_simm16_bounds_at_and_offset() {
        let at: usize = kani::any();
        let target: usize = kani::any();
        let len: usize = kani::any();
        match checked_branch_simm16(at, target, len) {
            Ok(simm) => {
                assert!(at < len);
                let decoded = (simm as i16) as i128;
                assert!((-32768..32768).contains(&decoded));
                assert_eq!(at as i128 + 1 + decoded, target as i128);
            }
            Err(_) => {
                assert!(at >= len || !(-32768..32768).contains(&((target as i128) - (at as i128 + 1))));
            }
        }
    }

    #[kani::proof]
    fn checked_ds_offset_never_overflows_u16() {
        let base: u16 = kani::any();
        let delta: u32 = kani::any();
        if let Some(sum) = checked_ds_offset(base, delta) {
            assert_eq!(u32::from(sum), u32::from(base) + delta);
        } else {
            assert!(u64::from(base) + u64::from(delta) > u16::MAX as u64);
        }
    }

    #[kani::proof]
    fn inline_const_returns_valid_encoding_range() {
        let bits: u32 = kani::any();
        if let Some(c) = inline_const(bits) {
            assert!((128..=208).contains(&c) || (240..=247).contains(&c));
        }
    }
}
