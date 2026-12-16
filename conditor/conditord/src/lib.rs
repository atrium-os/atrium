//! `conditord` library modules exposed for integration testing and daemon entry point.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod disks;
pub mod install;
pub mod probe;
pub mod server;

#[cfg(test)]
mod w15_tests {
    use conditor_proto::{ALIGNMENT_BYTES, TpmTier};

    use crate::disks::{align_up_1m, aligned_free_span};
    use crate::probe::classify_tpm_tier;

    #[test]
    fn alignment_clamped_free_span_and_tpm_tier_guards() {
        assert_eq!(align_up_1m(u64::MAX), u64::MAX);
        assert_eq!(align_up_1m(ALIGNMENT_BYTES + 1), ALIGNMENT_BYTES * 2);
        // Past-end partition offset must clamp to end_aligned instead of overshooting.
        let end_aligned = ALIGNMENT_BYTES * 16;
        assert_eq!(
            aligned_free_span(ALIGNMENT_BYTES * 2, ALIGNMENT_BYTES * 32, end_aligned),
            Some((ALIGNMENT_BYTES * 2, ALIGNMENT_BYTES * 14))
        );
        assert_eq!(classify_tpm_tier(false, false, true, false), TpmTier::N);
        assert_eq!(classify_tpm_tier(true, true, true, false), TpmTier::N);
        assert_eq!(classify_tpm_tier(true, false, true, false), TpmTier::T);
        assert_eq!(classify_tpm_tier(true, false, true, true), TpmTier::M);
    }
}

#[cfg(kani)]
mod verification {
    use conditor_proto::{ALIGNMENT_BYTES, TpmTier};

    use crate::disks::{align_up_1m, aligned_free_span};
    use crate::probe::classify_tpm_tier;

    #[kani::proof]
    fn prove_align_up_1m_aligned_and_monotonic() {
        let v: u64 = kani::any();
        let aligned = align_up_1m(v);
        assert!(aligned >= v);
        if v <= u64::MAX - ALIGNMENT_BYTES {
            assert_eq!(aligned % ALIGNMENT_BYTES, 0);
            assert!(aligned - v < ALIGNMENT_BYTES);
        }
    }

    #[kani::proof]
    fn prove_aligned_free_span_bounded_and_aligned() {
        let cursor: u64 = kani::any();
        let limit: u64 = kani::any();
        let end_aligned: u64 = kani::any();
        if let Some((start, size)) = aligned_free_span(cursor, limit, end_aligned) {
            assert_eq!(start % ALIGNMENT_BYTES, 0);
            assert_eq!(size % ALIGNMENT_BYTES, 0);
            assert!(size >= ALIGNMENT_BYTES);
            assert!(start >= cursor);
            let end = start.checked_add(size).unwrap();
            assert!(end <= end_aligned);
            assert!(end <= limit);
        }
    }

    #[kani::proof]
    fn prove_classify_tpm_tier_fail_closed() {
        let present: bool = kani::any();
        let known_bad: bool = kani::any();
        let secure_boot: bool = kani::any();
        let setup_mode: bool = kani::any();
        let tier = classify_tpm_tier(present, known_bad, secure_boot, setup_mode);
        if !present || known_bad {
            assert_eq!(tier, TpmTier::N);
        } else if secure_boot && !setup_mode {
            assert_eq!(tier, TpmTier::T);
        } else {
            assert_eq!(tier, TpmTier::M);
        }
    }
}
