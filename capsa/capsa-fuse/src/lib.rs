//! Capsa's FUSE server (docs/spec/device-assignment.md §4.6).
//!
//! It is handed two open file descriptors and nothing else: the partition
//! and `/dev/fuse` (already mounted by jaild, outside the jail). It speaks
//! the FUSE kernel protocol directly, so the kernel side it talks to is
//! FreeBSD's `fusefs(5)` (or Linux's, for host tests) and the parsing of
//! untrusted media happens here, in a jail, in Rust.
//!
//! Requests from the kernel are trusted only as far as their framing: every
//! length is checked before use, and a malformed request gets `EINVAL`.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod backend;
pub mod proto;
pub mod server;
pub mod local;
#[cfg(feature = "tessera")]
pub mod tessera;

pub use backend::{Attr, Backend};
pub use server::{serve, Options};

#[cfg(test)]
mod w15_tests {
    use super::*;

    #[test]
    fn proto_overflow_and_reply_guards() {
        let bytes = [1u8, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(proto::u32le(&bytes, usize::MAX - 2), None);
        assert_eq!(proto::u64le(&bytes, usize::MAX - 6), None);
        assert_eq!(proto::u32le(&bytes, 0), Some(0x0403_0201));
        assert_eq!(proto::u64le(&bytes, 0), Some(0x0807_0605_0403_0201));

        assert_eq!(proto::checked_dirent_len(usize::MAX - 10), None);
        assert_eq!(proto::checked_dirent_len(0), Some(24));
        assert_eq!(proto::checked_dirent_len(1), Some(32));
        assert_eq!(proto::checked_dirent_len(8), Some(32));
        assert_eq!(proto::checked_dirent_len(9), Some(40));

        // i32::MIN must saturate rather than panic on negation.
        let r = proto::reply(42, i32::MIN, &[]);
        assert_eq!(r.len(), proto::OUT_HEADER);
        assert_eq!(proto::u32le(&r, 4), Some(i32::MAX as u32));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_u32le_u64le_never_overflow_or_panic() {
        let buf: [u8; 12] = kani::any();
        let off: usize = kani::any();
        match proto::u32le(&buf, off) {
            Some(_) => {
                assert!(off <= buf.len() - 4);
            }
            None => {
                assert!(off > buf.len() - 4);
            }
        }
        match proto::u64le(&buf, off) {
            Some(_) => {
                assert!(off <= buf.len() - 8);
            }
            None => {
                assert!(off > buf.len() - 8);
            }
        }
    }

    #[kani::proof]
    fn prove_proto_parse_enforces_exact_len_and_in_header() {
        let buf: [u8; 48] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        match proto::parse(&buf[..len]) {
            Some(req) => {
                assert!(len >= proto::IN_HEADER);
                assert_eq!(proto::u32le(&buf[..len], 0), Some(len as u32));
                assert_eq!(req.body.len(), len - proto::IN_HEADER);
            }
            None => {
                assert!(len < proto::IN_HEADER || proto::u32le(&buf[..len], 0) != Some(len as u32));
            }
        }
    }

    #[kani::proof]
    fn prove_checked_dirent_len_aligned_and_bounded() {
        let name_len: usize = kani::any();
        match proto::checked_dirent_len(name_len) {
            Some(total) => {
                assert_eq!(total % 8, 0);
                assert!(total >= 24 + name_len);
                assert!(total - (24 + name_len) < 8);
            }
            None => {
                assert!(24usize.checked_add(name_len).and_then(|v| v.checked_next_multiple_of(8)).is_none());
            }
        }
    }
}
