//! Host tests for atrium-gpu-amd's pure Rust modules (no kernel KPI): the
//! firmware header parser and the IP discovery reader. The kmod includes the
//! same files by path (../rs), so these tests exercise the code that ships.
#![no_std]

#[path = "../../rs/fw.rs"]
pub mod fw;
#[path = "../../rs/discovery.rs"]
pub mod discovery;
#[path = "../../rs/ipinfo.rs"]
pub mod ipinfo;
#[path = "../../rs/psp_plan.rs"]
pub mod psp_plan;
#[path = "../../rs/ip_fw.rs"]
pub mod ip_fw;
#[path = "../../rs/power.rs"]
pub mod power;
#[path = "../../rs/smu_metrics.rs"]
pub mod smu_metrics;
#[path = "../../rs/sched_policy.rs"]
pub mod sched_policy;

#[cfg(test)]
extern crate std;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod w20_tests {
    use super::fw::{CommonHeader, FwError, Region, COMMON_HEADER_LEN};

    #[test]
    fn region_bounds_and_common_header_truncation() {
        assert_eq!(Region::checked(16, 12, 4), Ok(Region { offset: 12, size: 4 }));
        assert_eq!(Region::checked(16, u32::MAX, 1), Err(FwError::RegionOutOfBounds));
        assert_eq!(Region { offset: u32::MAX, size: 8 }.bytes(&[0u8; 8]), None);

        let short = [0u8; COMMON_HEADER_LEN - 1];
        assert_eq!(CommonHeader::parse(&short), Err(FwError::Truncated));

        let mut mismatch = [0u8; COMMON_HEADER_LEN];
        mismatch[0..4].copy_from_slice(&99u32.to_le_bytes());
        assert_eq!(CommonHeader::parse(&mismatch), Err(FwError::SizeMismatch));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::fw::{CommonHeader, FwError, Region, COMMON_HEADER_LEN};

    #[kani::proof]
    fn verify_region_checked_implies_bytes_in_bounds() {
        let buf: [u8; 16] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 16);
        let offset: u32 = kani::any();
        let size: u32 = kani::any();
        if let Ok(r) = Region::checked(len, offset, size) {
            let slice = r.bytes(&buf[..len]);
            assert!(slice.is_some());
            assert_eq!(slice.unwrap().len(), size as usize);
        }
    }

    #[kani::proof]
    fn verify_region_bytes_never_panics_on_overflow() {
        let buf: [u8; 8] = kani::any();
        let offset: u32 = kani::any();
        let size: u32 = kani::any();
        let got = Region { offset, size }.bytes(&buf);
        if (offset as u64) + (size as u64) > 8 {
            assert!(got.is_none());
        } else {
            assert!(got.is_some());
        }
    }

    #[kani::proof]
    fn verify_common_header_parse_rejects_short_buf() {
        let buf: [u8; 32] = kani::any();
        let len: usize = kani::any();
        kani::assume(len < COMMON_HEADER_LEN);
        assert_eq!(CommonHeader::parse(&buf[..len]), Err(FwError::Truncated));
    }
}
