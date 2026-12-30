//! `cargo atrium` (dev-tools.md §5.5, app-composition.md §6): the engine
//! under Artifex's New project, composition panel and fuzz panel; the CLI
//! is the same engine for people who prefer it.

pub mod check;
pub mod new;
pub mod cross;
pub mod registry;
pub mod fuzz;
pub mod worker;
pub mod bundle;
pub mod programs;
pub mod icon;
pub mod level;

#[cfg(test)]
mod w17_tests {
    use super::bundle;

    #[test]
    fn elf_bounds_and_vaddr_mapping_never_overflow() {
        let buf = [1u8, 2, 3, 4];
        assert_eq!(bundle::checked_elf_slice(&buf, usize::MAX, 2), None);
        assert_eq!(bundle::checked_elf_slice(&buf, 2, usize::MAX), None);
        assert_eq!(bundle::checked_elf_slice(&buf, 1, 2), Some(&buf[1..3]));

        assert_eq!(bundle::checked_vaddr_to_offset(100, u64::MAX - 5, 10, 0), None);
        assert_eq!(bundle::checked_vaddr_to_offset(0x1010, 0x1000, 0x100, u64::MAX - 5), None);
        assert_eq!(bundle::checked_vaddr_to_offset(0x1010, 0x1000, 0x100, 0x400), Some(0x410));

        assert_eq!(bundle::checked_dyn_entry_offsets(usize::MAX - 4, usize::MAX), None);
        assert_eq!(bundle::checked_dyn_entry_offsets(16, 32), Some((16, 24, 32)));
        assert_eq!(bundle::checked_dyn_entry_offsets(17, 32), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::bundle;

    #[kani::proof]
    fn prove_checked_elf_slice_in_bounds() {
        let buf: [u8; 8] = kani::any();
        let off: usize = kani::any();
        let len: usize = kani::any();
        match bundle::checked_elf_slice(&buf, off, len) {
            Some(s) => {
                assert!(off <= buf.len() && len <= buf.len() - off);
                assert_eq!(s.len(), len);
            }
            None => {
                assert!(off.checked_add(len).is_none_or(|end| end > buf.len()));
            }
        }
    }

    #[kani::proof]
    fn prove_checked_vaddr_to_offset_overflow_safe() {
        let v: u64 = kani::any();
        let va: u64 = kani::any();
        let sz: u64 = kani::any();
        let off: u64 = kani::any();
        if let Some(res) = bundle::checked_vaddr_to_offset(v, va, sz, off) {
            assert!(v >= va && v - va < sz);
            assert_eq!(res as u64, off + (v - va));
        }
    }

    #[kani::proof]
    fn prove_checked_dyn_entry_offsets_bounded() {
        let cur: usize = kani::any();
        let end: usize = kani::any();
        match bundle::checked_dyn_entry_offsets(cur, end) {
            Some((t, v, next)) => {
                assert_eq!(t, cur);
                assert_eq!(v, cur + 8);
                assert_eq!(next, cur + 16);
                assert!(next <= end);
            }
            None => {
                assert!(cur.checked_add(16).is_none_or(|n| n > end));
            }
        }
    }
}
