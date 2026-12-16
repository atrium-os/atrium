//! SPIR-V byte-offset table for source-location
//! preservation through the IR.
//!
//! rspirv's `dr::Loader` produces `Instruction`s with no
//! source-position attached. To preserve the SPIR-V byte
//! offset of each instruction through the IR (constraint
//! A2 — the PC-map sidecar reads this for crash triage),
//! we walk the raw word stream in parallel with the
//! Loader's parse and record the byte offset where each
//! instruction starts.
//!
//! The walker is a tiny independent SPIR-V parser:
//!
//! - first 5 words (20 bytes) = module header
//! - each subsequent instruction starts with a header
//!   word: high 16 bits = total word count (including the
//!   header word itself), low 16 bits = opcode
//! - the instruction's byte offset is the sum of all
//!   preceding instruction word counts × 4 + 20
//!
//! The instruction order in our table matches
//! `dr::Module::types_global_values` ++ all
//! `Function::blocks[*].instructions` ++ `Function::end`
//! when walking the module top-to-bottom, but we don't
//! rely on that alignment — instead the frontend
//! function-pass passes an instruction index through to
//! `OffsetTable::get`.
//!
//! Today the function pass passes a per-function counter
//! that increments per instruction it sees. Phase 1 v3
//! could replace this with `rspirv::binary::Consumer`
//! impl-based parsing to get instruction-by-instruction
//! offset attribution directly from the parser — but the
//! simple zip-by-order approach below is enough for
//! crash-triage's needs and avoids a parser rewrite.

use crate::error::FrontendError;

/// Byte offsets of each SPIR-V instruction in source
/// order.
#[derive(Debug, Clone, Default)]
pub struct OffsetTable {
    /// `offsets[i]` = byte offset of the i-th instruction
    /// in the source SPIR-V byte stream (counting from
    /// the start of the file, not from after the header).
    pub offsets: Vec<u32>,
}

#[inline]
pub(crate) fn spirv_header_ok(len: usize) -> bool {
    len >= 20 && (len & 3) == 0 && len <= u32::MAX as usize
}

#[inline]
pub(crate) fn spirv_step(byte_off: usize, word_count: u16, total_len: usize) -> Option<(u32, usize)> {
    if word_count == 0 {
        return None;
    }
    let off_u32 = u32::try_from(byte_off).ok()?;
    let instr_bytes = (word_count as usize).checked_mul(4)?;
    let next = byte_off.checked_add(instr_bytes)?;
    if next > total_len {
        return None;
    }
    Some((off_u32, next))
}

#[inline]
pub(crate) fn checked_inline_budget(
    cur_insts: usize,
    add_insts: usize,
    cur_blocks: usize,
    add_blocks: usize,
    max_insts: usize,
    max_blocks: usize,
) -> Option<(usize, usize)> {
    let insts = cur_insts.checked_add(add_insts).filter(|&n| n <= max_insts)?;
    let blocks = cur_blocks.checked_add(add_blocks).filter(|&n| n <= max_blocks)?;
    Some((insts, blocks))
}

impl OffsetTable {
    /// Walk the SPIR-V byte stream and record offsets.
    pub fn build(spirv: &[u8]) -> Result<Self, FrontendError> {
        if spirv.len() < 20 {
            return Err(FrontendError::Malformed(
                "SPIR-V shorter than 5-word header".to_string(),
            ));
        }
        if !spirv_header_ok(spirv.len()) {
            return Err(FrontendError::Malformed(format!(
                "SPIR-V byte length {} is invalid (must be a 4-byte multiple fitting in u32)",
                spirv.len(),
            )));
        }

        let mut offsets = Vec::new();
        let mut byte_off: usize = 20; // skip header

        while byte_off < spirv.len() {
            // Instruction header word: high 16 = word count
            // (including the header itself), low 16 = opcode.
            let header = u32::from_le_bytes(
                spirv[byte_off..byte_off + 4].try_into().unwrap(),
            );
            let word_count_u16 = (header >> 16) as u16;
            if word_count_u16 == 0 {
                return Err(FrontendError::Malformed(format!(
                    "instruction at byte offset {byte_off} has word_count=0",
                )));
            }
            let Some((off_u32, next)) = spirv_step(byte_off, word_count_u16, spirv.len()) else {
                return Err(FrontendError::Malformed(format!(
                    "instruction at byte offset {byte_off} claims word_count {} \
                     which overruns the {}-byte module",
                    word_count_u16, spirv.len(),
                )));
            };
            offsets.push(off_u32);
            byte_off = next;
        }
        Ok(OffsetTable { offsets })
    }

    /// Byte offset of the n-th instruction, or 0 if out
    /// of range. Out-of-range returns are fine: they just
    /// mean the PC-map sidecar attributes the crash to
    /// "start of shader" instead of a specific
    /// instruction.
    pub fn get(&self, index: usize) -> u32 {
        self.offsets.get(index).copied().unwrap_or(0)
    }

    /// Total instruction count (for diagnostic).
    pub fn len(&self) -> usize { self.offsets.len() }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool { self.offsets.is_empty() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A SPIR-V byte stream with a header + three trivial
    /// instructions (Nop, Nop, Nop). Each Nop is a single
    /// word (header word with word_count=1, opcode=0).
    fn three_nops() -> Vec<u8> {
        let mut buf = Vec::new();
        // SPIR-V magic + version + generator + bound +
        // reserved (5 words).
        buf.extend_from_slice(&0x0723_2037u32.to_le_bytes()); // magic
        buf.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // version 1.0
        buf.extend_from_slice(&0x0008_0001u32.to_le_bytes()); // generator
        buf.extend_from_slice(&10u32.to_le_bytes());          // id bound
        buf.extend_from_slice(&0u32.to_le_bytes());           // reserved
        // Three OpNops (word_count=1, opcode=0).
        let nop_header = (1u32 << 16) | 0;
        buf.extend_from_slice(&nop_header.to_le_bytes());
        buf.extend_from_slice(&nop_header.to_le_bytes());
        buf.extend_from_slice(&nop_header.to_le_bytes());
        buf
    }

    #[test]
    fn build_walks_three_nops() {
        let bytes = three_nops();
        let table = OffsetTable::build(&bytes).unwrap();
        assert_eq!(table.len(), 3);
        assert_eq!(table.offsets, vec![20, 24, 28]);
    }

    #[test]
    fn rejects_truncated_header() {
        let err = OffsetTable::build(&[0u8; 10]).unwrap_err();
        assert!(matches!(err, FrontendError::Malformed(_)));
    }

    #[test]
    fn rejects_non_word_aligned_size() {
        let bytes = vec![0u8; 25];
        let err = OffsetTable::build(&bytes).unwrap_err();
        assert!(matches!(err, FrontendError::Malformed(_)));
    }

    #[test]
    fn rejects_zero_word_count() {
        let mut bytes = three_nops();
        // Corrupt the first Nop's header to have word_count = 0.
        bytes[20] = 0;
        bytes[21] = 0;
        bytes[22] = 0;
        bytes[23] = 0;
        let err = OffsetTable::build(&bytes).unwrap_err();
        assert!(matches!(err, FrontendError::Malformed(_)));
    }

    #[test]
    fn rejects_overrunning_instruction() {
        let mut bytes = three_nops();
        // Last Nop claims word_count = 999, far past end.
        let huge = ((999u32) << 16) | 0;
        bytes[28..32].copy_from_slice(&huge.to_le_bytes());
        let err = OffsetTable::build(&bytes).unwrap_err();
        assert!(matches!(err, FrontendError::Malformed(_)));
    }

    #[test]
    fn get_out_of_range_returns_zero() {
        let bytes = three_nops();
        let table = OffsetTable::build(&bytes).unwrap();
        assert_eq!(table.get(0), 20);
        assert_eq!(table.get(2), 28);
        assert_eq!(table.get(99), 0);
    }
}

#[cfg(test)]
mod w18_tests {
    use super::*;

    #[test]
    fn spirv_header_step_and_budget_reject_overflow_and_zero_words() {
        assert!(!spirv_header_ok(19));
        assert!(!spirv_header_ok(21));
        assert!(spirv_header_ok(20));

        assert_eq!(spirv_step(20, 0, 100), None);
        assert_eq!(spirv_step(20, u16::MAX, 100), None);
        assert_eq!(spirv_step(usize::MAX - 2, 1, usize::MAX), None);
        assert_eq!(spirv_step(20, 2, 28), Some((20, 28)));

        assert_eq!(checked_inline_budget(usize::MAX, 1, 0, 1, 100, 100), None);
        assert_eq!(checked_inline_budget(50, 51, 0, 1, 100, 100), None);
        assert_eq!(checked_inline_budget(50, 50, 10, 5, 100, 100), Some((100, 15)));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn spirv_header_ok_requires_header_and_alignment() {
        let len: usize = kani::any();
        let ok = spirv_header_ok(len);
        if ok {
            assert!(len >= 20 && len % 4 == 0 && len <= u32::MAX as usize);
        } else {
            assert!(len < 20 || len % 4 != 0 || len > u32::MAX as usize);
        }
    }

    #[kani::proof]
    fn spirv_step_no_overflow_and_bounded() {
        let off: usize = kani::any();
        let wc: u16 = kani::any();
        let total: usize = kani::any();
        if let Some((u, next)) = spirv_step(off, wc, total) {
            assert!(wc >= 1);
            assert_eq!(u as usize, off);
            assert!(next > off);
            assert!(next <= total);
        }
    }

    #[kani::proof]
    fn checked_inline_budget_never_exceeds_caps() {
        let ci: usize = kani::any();
        let ai: usize = kani::any();
        let cb: usize = kani::any();
        let ab: usize = kani::any();
        let mi: usize = kani::any();
        let mb: usize = kani::any();
        if let Some((ni, nb)) = checked_inline_budget(ci, ai, cb, ab, mi, mb) {
            assert!(ni >= ci && ni >= ai && ni <= mi);
            assert!(nb >= cb && nb >= ab && nb <= mb);
        }
    }
}
