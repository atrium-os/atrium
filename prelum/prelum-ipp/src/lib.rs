//! `prelum-ipp` (printing.md §6.3, §7.3): talks IPP to one printer for
//! prelumd. [`conn`] is one request over HTTP/1.1 (plain or TLS, the key
//! pinned in [`tls`]); [`worker`] is the jailed process's loop.

#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

mod auth;
pub mod conn;
pub mod tls;
pub mod worker;

#[cfg(kani)]
mod verification {
    use crate::tls::tlv;
    use crate::worker::{next_request_id, split_uri_bytes};

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_tls_tlv_bounds_total() {
        let len: usize = kani::any();
        kani::assume(len <= 24);
        let buf: [u8; 24] = kani::any();
        let slice = &buf[..len];
        if let Some((tag, whole, content, rest)) = tlv(slice) {
            assert!(whole.len() <= len);
            assert_eq!(whole.len() + rest.len(), len);
            assert!(content.len() <= whole.len());
            assert_eq!(whole[0], tag);
        }
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn prove_split_uri_bytes_isolation() {
        let len: usize = kani::any();
        kani::assume(len <= 12);
        let buf: [u8; 12] = kani::any();
        if let Some((tls, host, path)) = split_uri_bytes(&buf[..len]) {
            assert!(!host.is_empty() && host.len() <= 1023);
            assert!(!path.is_empty() && path.len() <= 1023);
            assert!(path[0] == b'/');
            assert!(!host.contains(&b'@'));
            if tls {
                assert!(len > 7);
            } else {
                assert!(len > 6);
            }
        }
    }

    #[kani::proof]
    fn prove_next_request_id_bounds_total() {
        let cur: u32 = kani::any();
        let next = next_request_id(cur);
        assert!(next >= 1 && next <= i32::MAX as u32);
    }
}
