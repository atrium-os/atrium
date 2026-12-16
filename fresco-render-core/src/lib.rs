//! The portable core of a Fresco window renderer (docs/spec/fenestra.md §14.1).
//!
//! Everything here builds and tests on any host (Linux, macOS, FreeBSD): it
//! turns a window's validated scene, as `fresco_scene_server` holds it, into
//! the compute kernels' packed `fresco_compute::Frame` ([`pack`]), and draws
//! windows with sprites on the CPU ([`sprites`]). frescod's renderer jail and
//! Fenestra's viewers both use it, so a remote viewer draws a scene with
//! exactly the code the host would.

#![deny(clippy::undocumented_unsafe_blocks)]

mod mesh;
pub mod pack;
pub mod physical;
pub mod sprites;
pub mod record;
pub mod stream;

#[cfg(test)]
mod w15_tests {
    use super::*;

    #[test]
    fn stream_framing_pending_budget_and_sprite_rects() {
        assert!(matches!(stream::checked_record_span(&[0, 0, 0, 0]), Err(stream::StreamError::Framing(_))));
        assert!(matches!(stream::checked_record_span(&[0xff, 0xff, 0xff, 0xff]), Err(stream::StreamError::TooBig)));
        assert_eq!(stream::checked_record_span(&[2, 0, 0, 0, 1]).unwrap(), None);
        assert_eq!(stream::checked_record_span(&[2, 0, 0, 0, 1, 2]).unwrap(), Some((6, 2)));

        assert_eq!(stream::checked_pending_total(stream::MAX_FRAME_BYTES, 0, 1), None);
        assert_eq!(stream::checked_pending_total(10, stream::MAX_FRAME_RECORDS, 0), None);
        assert_eq!(stream::checked_pending_total(10, 0, usize::MAX), None);
        assert_eq!(stream::checked_pending_total(10, 1, 5), Some(15));

        let a = [10, 10, 30, 30];
        let b = [20, 20, 40, 40];
        let m = sprites::meet(a, b);
        assert!(!sprites::empty(m));
        assert_eq!(m, [20, 20, 30, 30]);
        assert_eq!(sprites::union(a, b), [10, 10, 40, 40]);
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_checked_record_span_bounds_and_no_wrap() {
        let buf: [u8; 16] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        if let Ok(Some((end, rec_len))) = stream::checked_record_span(slice) {
            assert!(rec_len >= 1 && rec_len <= stream::MAX_RECORD);
            assert_eq!(end, 4 + rec_len);
            assert!(end <= slice.len());
        }
    }

    #[kani::proof]
    fn prove_checked_pending_total_never_exceeds_ceilings() {
        let cur: usize = kani::any();
        let count: usize = kani::any();
        let body_len: usize = kani::any();
        match stream::checked_pending_total(cur, count, body_len) {
            Some(total) => {
                assert!(count < stream::MAX_FRAME_RECORDS);
                assert!(total >= cur && total <= stream::MAX_FRAME_BYTES);
                assert_eq!(total - cur, body_len);
            }
            None => {
                assert!(
                    count >= stream::MAX_FRAME_RECORDS
                        || cur.checked_add(body_len).is_none_or(|b| b > stream::MAX_FRAME_BYTES)
                );
            }
        }
    }

    #[kani::proof]
    fn prove_sprite_meet_and_union_monotonic() {
        let a: [u32; 4] = kani::any();
        let b: [u32; 4] = kani::any();
        let m = sprites::meet(a, b);
        let u = sprites::union(a, b);
        if !sprites::empty(a) && !sprites::empty(b) {
            assert!(!sprites::empty(u));
            assert!(u[0] <= a[0] && u[0] <= b[0]);
            assert!(u[1] <= a[1] && u[1] <= b[1]);
            assert!(u[2] >= a[2] && u[2] >= b[2]);
            assert!(u[3] >= a[3] && u[3] >= b[3]);
            if !sprites::empty(m) {
                assert!(m[0] >= a[0] && m[0] >= b[0]);
                assert!(m[2] <= a[2] && m[2] <= b[2]);
            }
        }
    }
}
