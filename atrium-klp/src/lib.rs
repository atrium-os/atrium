//! `atrium-klp`: Clean-room host live-patch builder (`atrium-klp`) and
//! FreeBSD guest CLI (`klpctl`) for Atrium bootless updates.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod abi;
pub mod denylist;
pub mod diff;
pub mod dwarf;
pub mod emit;
pub mod sig;

#[cfg(test)]
mod tests {
    use crate::sig::parse_gnu_build_id_note_slice;

    #[test]
    fn parse_gnu_build_id_note_rejects_huge_sizes_without_overflow() {
        let mut buf = [0u8; 16];
        buf[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        buf[4..8].copy_from_slice(&20u32.to_le_bytes());
        buf[8..12].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(parse_gnu_build_id_note_slice(&buf), None);

        let mut wrap = [0u8; 20];
        wrap[0..4].copy_from_slice(&(u32::MAX - 3).to_le_bytes());
        wrap[4..8].copy_from_slice(&32u32.to_le_bytes());
        wrap[8..12].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(parse_gnu_build_id_note_slice(&wrap), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use crate::abi::{KlpFuncDesc, KlpRelocDesc};
    use crate::denylist::{valid_arm64_prologue_bytes, valid_x86_64_prologue_bytes};
    use crate::sig::parse_gnu_build_id_note_slice;

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_gnu_build_id_note_no_overflow() {
        let len: usize = kani::any();
        kani::assume(len <= 20);
        let buf: [u8; 20] = kani::any();
        if let Some(desc) = parse_gnu_build_id_note_slice(&buf[..len]) {
            assert!(desc.len() <= len - 16);
        }
    }

    #[kani::proof]
    fn prove_prologue_validators_total_and_min_len() {
        let len: usize = kani::any();
        kani::assume(len <= 14);
        let code: [u8; 14] = kani::any();
        if valid_arm64_prologue_bytes(&code[..len]) {
            assert!(len >= 8);
        }
        if valid_x86_64_prologue_bytes(&code[..len]) {
            assert!(len >= 6);
        }
    }

    #[kani::proof]
    #[kani::unwind(130)]
    fn prove_klp_desc_binary_roundtrip_and_len_checks() {
        let len: usize = kani::any();
        kani::assume(len <= 242);
        let buf = [0u8; 242];
        if len != 240 {
            assert!(KlpFuncDesc::from_le_bytes(&buf[..len]).is_none());
        }
        if len != 224 {
            assert!(KlpRelocDesc::from_le_bytes(&buf[..len]).is_none());
        }
        let fd = KlpFuncDesc {
            magic: kani::any(),
            version: kani::any(),
            target_obj: [0; 64],
            old_name: [0; 128],
            old_sympos: kani::any(),
            new_addr: kani::any(),
            old_size: kani::any(),
            new_size: kani::any(),
            flags: kani::any(),
            reserved: kani::any(),
        };
        assert_eq!(KlpFuncDesc::from_le_bytes(&fd.to_le_bytes()), Some(fd));
    }
}
