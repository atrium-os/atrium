//! aura-mlme's logic (docs/spec/wifi.md §3.4, §8.3): element parsing, the
//! management frames a station sends, and the station state machine. The
//! binary adds the I/O: `/dev/aura/ctlN`, the atrium-net socket and the
//! link to aura-keys.

#![forbid(unsafe_code)]

pub mod ie;
pub mod mgmt;
pub mod sta;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod w14_tests {
    use crate::ie::{self, Security};
    use crate::mgmt;

    #[test]
    fn short_frames_and_short_rsne_never_panic() {
        for len in 0..=24 {
            let f = vec![0xFFu8; len];
            let _ = mgmt::subtype(&f);
            let _ = mgmt::protected(&f);
            let _ = mgmt::addr1(&f);
            let _ = mgmt::addr2(&f);
            let _ = mgmt::addr3(&f);
            assert_eq!(mgmt::reason(&f), None);
            assert_eq!(mgmt::parse_auth(&f), None);
            assert_eq!(mgmt::parse_assoc_resp(&f), None);
            assert_eq!(mgmt::parse_sa_query(&f), None);
        }
        assert_eq!(ie::security(0, Some(&[]), false), Security::Refused("bad-rsne"));
        assert_eq!(ie::security(0, Some(&[48]), false), Security::Refused("bad-rsne"));
    }
}

#[cfg(kani)]
mod verification {
    use crate::ie::{self, Ies};
    use crate::mgmt;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_ies_iterator_bounds_total() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        let mut iter = Ies::new(slice);
        let mut consumed = 0usize;
        while let Some((_id, body)) = iter.next() {
            assert!(body.len() <= 255);
            consumed += 2 + body.len();
            assert!(consumed <= len);
        }
        let rem = len - consumed;
        if rem > 0 {
            assert!(rem < 2 || rem < 2 + slice[consumed + 1] as usize);
        }
    }

    #[kani::proof]
    fn prove_mgmt_accessors_never_panic_on_short_frames() {
        let buf: [u8; 24] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let f = &buf[..len];
        let _ = mgmt::subtype(f);
        let _ = mgmt::protected(f);
        let _ = mgmt::addr1(f);
        let _ = mgmt::addr2(f);
        let _ = mgmt::addr3(f);
        assert!(mgmt::reason(f).is_none());
        assert!(mgmt::parse_auth(f).is_none());
        assert!(mgmt::parse_assoc_resp(f).is_none());
        assert!(mgmt::parse_sa_query(f).is_none());
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn prove_rate_bits_mask_is_12_bit() {
        let buf: [u8; 6] = kani::any();
        let len: usize = kani::any();
        let basic: bool = kani::any();
        kani::assume(len <= buf.len());
        let bits = ie::rate_bits(&buf[..len], basic);
        assert_eq!(bits & !0x0fff, 0);
    }
}
