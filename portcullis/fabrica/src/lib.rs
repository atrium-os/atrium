//! **Fabrica** — Atrium's hermetic, air-gapped, reproducible source-build and
//! catalog-rebuild engine (`docs/spec/fabrica.md`, `docs/spec/opifex.md` §10.5).
//!
//! *"Fabrica builds the bundle; Opifex verifies and installs it."*
//!
//! Architecture (strict 4-phase pipeline):
//! 1. [`fetch`]: Phase 1 Fetch & Verify — zero code execution, bounded reads,
//!    SHA-256 verification before tar extraction, `Cargo.lock` and `[[patch]]`
//!    verification, upstream `.cargo/` rejection, offline vendored config.
//! 2. [`build`]: Phase 2 Hermetic Offline Reproducible Builder — [`build::SandboxBackend`]
//!    with [`build::HostIsolated`] (cleared env, `--offline --locked`, fixed
//!    remap prefixes, bounded output & timeout) and [`build::FreeBsdJailPlan`]
//!    (validated FreeBSD `jail.conf`, `nullfs` fstab, and `rctl` plan).
//! 3. [`audit`]: Phase 3 Hostile-Output Audit & Pack — `O_NOFOLLOW` tree audit,
//!    permissive SPDX transitive license audit, `portcullis_toml::validate`,
//!    unsigned `opifex::app::pack`, and 4-field `opifex::sign::read`.
//! 4. [`rebuild`]: Phase 4 Match-vs-`dev.` Identity Gate — requires exact match
//!    on BOTH `content` and `manifest` SHA-256 to preserve publisher identity;
//!    any divergence produces file-level diffs and downgrades cleanly to an
//!    unsigned `dev.` bundle with all publisher signatures stripped.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod audit;
pub mod build;
pub mod fetch;
pub mod fleet;
pub mod jail_runner;
pub mod rebuild;
pub mod recipe;

#[cfg(test)]
mod w16_tests {
    use super::*;

    #[test]
    fn rel_path_tar_octal_and_jaild_frame_bounds() {
        assert!(recipe::is_safe_rel_path("src/main.rs", 64));
        assert!(!recipe::is_safe_rel_path("../etc/passwd", 64));
        assert!(!recipe::is_safe_rel_path("a//b", 64));
        assert!(!recipe::is_safe_rel_path("a/./b", 64));
        assert!(!recipe::is_safe_rel_path("/abs", 64));
        assert!(!recipe::is_safe_rel_path("dir/", 64));

        assert_eq!(fetch::parse_tar_octal_bytes(b"0000644\0"), Ok(0o644));
        assert!(fetch::parse_tar_octal_bytes(b"7777777777777777777777").is_err());
        assert_eq!(fetch::checked_tar_padding(0), Some((0, 0)));
        assert_eq!(fetch::checked_tar_padding(1), Some((511, 512)));
        assert_eq!(fetch::checked_tar_padding(u64::MAX), None);

        assert_eq!(jail_runner::checked_jaild_frame_len(0), Some(0));
        assert_eq!(
            jail_runner::checked_jaild_frame_len(jail_runner::JAILD_MAX_FRAME_BYTES),
            Some(jail_runner::JAILD_MAX_FRAME_BYTES as usize)
        );
        assert_eq!(
            jail_runner::checked_jaild_frame_len(jail_runner::JAILD_MAX_FRAME_BYTES + 1),
            None
        );
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_safe_rel_path_bytes_rejects_traversal_and_bounds_len() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let max_len: usize = kani::any();
        let slice = &buf[..len];
        let ok = recipe::is_safe_rel_path_bytes(slice, max_len);
        if ok {
            assert!(!slice.is_empty() && slice.len() <= max_len);
            assert!(slice[0] != b'/' && slice[slice.len() - 1] != b'/');
            assert!(!slice.contains(&b'\\'));
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_tar_octal_and_padding_checked_no_overflow() {
        let buf: [u8; 8] = kani::any();
        let _ = fetch::parse_tar_octal_bytes(&buf);

        let raw_size: u64 = kani::any();
        if let Some((pad, total)) = fetch::checked_tar_padding(raw_size) {
            assert!(pad < 512);
            assert_eq!(total, raw_size + pad);
            assert_eq!(total % 512, 0);
        }
    }

    #[kani::proof]
    fn prove_jaild_frame_len_bounded_by_max_frame_bytes() {
        let len: u32 = kani::any();
        match jail_runner::checked_jaild_frame_len(len) {
            Some(n) => {
                assert!(n <= jail_runner::JAILD_MAX_FRAME_BYTES as usize);
            }
            None => {
                assert!(len > jail_runner::JAILD_MAX_FRAME_BYTES);
            }
        }
    }
}
