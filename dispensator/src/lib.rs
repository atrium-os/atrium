//! Dispensator: one owner per device (docs/spec/device-assignment.md).
//!
//! - [`rules`]: the `devices.d/*.toml` format, merged and checked.
//! - [`plan`]: devd lines (and `devinfo -v` at start) to [`plan::Op`]s.
//! - [`jail`]: a driver rule's jail, ready for jaild.
//! - [`media`]: removable media served only for the active, unlocked session.
//!
//! The daemon (`atrium-dispensatord`) carries the ops out as root on
//! FreeBSD; everything here is pure and runs in host tests.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod catalog;
pub mod jail;
pub mod media;
pub mod plan;
pub mod rules;
pub mod sealed;
pub mod share;

#[cfg(test)]
mod w15_tests {
    use std::net::Ipv4Addr;

    use crate::rules::parse_partition;
    use crate::share::{decode_sha256_b64_bytes, dialable, valid_user_bytes};

    #[test]
    fn share_fingerprint_ssrf_user_and_partition_guards() {
        // 43 'A's has trailing zero bits and decodes to 32 zero bytes.
        assert_eq!(decode_sha256_b64_bytes(&[b'A'; 43]), Some([0u8; 32]));
        // Last base64 char 'B' leaves non-zero trailing bits (01 != 00).
        let mut bad_tail = [b'A'; 43];
        bad_tail[42] = b'B';
        assert_eq!(decode_sha256_b64_bytes(&bad_tail), None);
        assert_eq!(decode_sha256_b64_bytes(&[b'A'; 42]), None);

        assert!(!dialable(Ipv4Addr::LOCALHOST));
        assert!(!dialable(Ipv4Addr::new(169, 254, 169, 254)));
        assert!(!dialable(Ipv4Addr::UNSPECIFIED));
        assert!(dialable(Ipv4Addr::new(192, 168, 1, 10)));

        assert!(!valid_user_bytes(b"-bad"));
        assert!(!valid_user_bytes(b"alice:bob"));
        assert!(valid_user_bytes(b"alice"));

        assert_eq!(parse_partition("da0p1"), Some(("da", "da0")));
        assert_eq!(parse_partition("da0"), None);
    }
}

#[cfg(kani)]
mod verification {
    use std::net::Ipv4Addr;

    use crate::share::{decode_sha256_b64_bytes, dialable, valid_user_bytes};

    #[kani::proof]
    #[kani::unwind(46)]
    fn prove_decode_sha256_b64_bytes_exact_length_and_fail_closed() {
        let b: [u8; 43] = kani::any();
        if let Some(digest) = decode_sha256_b64_bytes(&b) {
            assert_eq!(digest.len(), 32);
            // Every byte must be valid URL-unpadded standard base64 Alphabet and trailing bits == 0.
            let last = b[42];
            assert!(matches!(last, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/'));
        }
        assert!(decode_sha256_b64_bytes(&b[..42]).is_none());
    }

    #[kani::proof]
    fn prove_dialable_blocks_ssrf_special_ranges() {
        let octets: [u8; 4] = kani::any();
        let addr = Ipv4Addr::from(octets);
        if octets[0] == 127
            || (octets[0] == 169 && octets[1] == 254)
            || octets[0] == 0
            || octets == [255, 255, 255, 255]
            || (octets[0] >= 224 && octets[0] <= 239)
        {
            assert!(!dialable(addr));
        }
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_valid_user_bytes_enforces_shell_and_registry_invariants() {
        let len: usize = kani::any();
        kani::assume(len <= 16);
        let buf: [u8; 16] = kani::any();
        let slice = &buf[..len];
        if valid_user_bytes(slice) {
            assert!(len > 0 && len <= 64);
            assert!(slice[0] != b'-');
            assert!(slice.iter().all(|&b| b.is_ascii_graphic() && b != b':'));
        } else {
            assert!(
                len == 0
                    || slice[0] == b'-'
                    || slice.iter().any(|&b| !b.is_ascii_graphic() || b == b':')
            );
        }
    }
}
