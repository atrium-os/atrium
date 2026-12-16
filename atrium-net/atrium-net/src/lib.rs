//! atrium-net's logic, kept free of system calls so it runs in host tests.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod dot1x;
pub mod egress;
pub mod plan;
pub mod spawn;
pub mod wifi;
pub mod wrap;

#[cfg(target_os = "freebsd")]
pub mod sys;

/// Validate DNS name bytes (stripping trailing '.') for RFC-1035 framing:
/// `1..=253` bytes, each label `1..=63` ASCII alphanumeric or `'-'`.
pub(crate) fn valid_dns_name_bytes(raw: &[u8]) -> Option<usize> {
    let mut len = raw.len();
    while len > 0 && raw[len - 1] == b'.' {
        len -= 1;
    }
    if len == 0 || len > 253 {
        return None;
    }
    let mut label_len = 0usize;
    let mut i = 0usize;
    while i < len {
        let b = raw[i];
        if b == b'.' {
            if label_len == 0 || label_len > 63 {
                return None;
            }
            label_len = 0;
        } else if b.is_ascii_alphanumeric() || b == b'-' {
            label_len += 1;
            if label_len > 63 {
                return None;
            }
        } else {
            return None;
        }
        i += 1;
    }
    if label_len == 0 {
        return None;
    }
    Some(len)
}

/// The DNS-over-TLS check's question (atrium-net.md §8.1 P3): `name` A,
/// recursion desired. Empty if `name` is not a usable host name.
pub fn dot_query(id: u16, name: &str) -> Vec<u8> {
    let Some(clean_len) = valid_dns_name_bytes(name.as_bytes()) else {
        return Vec::new();
    };
    let clean = &name[..clean_len];
    let mut q = Vec::with_capacity(18 + clean.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for l in clean.split('.') {
        let Ok(llen) = u8::try_from(l.len()) else { return Vec::new() };
        q.push(llen);
        q.extend_from_slice(l.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    q
}

#[cfg(test)]
mod dot_tests {
    #[test]
    fn the_check_asks_the_servers_own_name() {
        let q = super::dot_query(0x1234, "dot.atrium.test");
        assert_eq!(&q[..12], &[0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&q[12..], b"\x03dot\x06atrium\x04test\x00\x00\x01\x00\x01");
        assert!(super::dot_query(1, "").is_empty());
        assert!(super::dot_query(1, "a..b").is_empty());
        assert!(super::dot_query(1, "bad name").is_empty());
    }
}

#[cfg(test)]
mod w16_tests {
    use super::*;

    #[test]
    fn dns_names_egress_flap_hold_and_virtual_port_guards() {
        assert_eq!(valid_dns_name_bytes(b"a.b."), Some(3));
        assert!(valid_dns_name_bytes(b".").is_none());
        assert!(valid_dns_name_bytes(b".a").is_none());
        assert!(valid_dns_name_bytes(b"a..b").is_none());
        assert!(valid_dns_name_bytes(&[b'a'; 64]).is_none());

        assert_eq!(egress::next_flap_count(u32::MAX, 100, 100), u32::MAX);
        assert_eq!(egress::compute_hold_ms(0, 0, 0), egress::HOLD_MS);
        assert_eq!(egress::compute_hold_ms(u32::MAX, 100, 100), egress::HOLD_MAX_MS);

        assert!(!plan::is_port_bytes(b"epair0a"));
        assert!(!plan::is_port_bytes(b"lo"));
        assert!(plan::is_port_bytes(b"tapir0"));
        assert!(plan::is_port_bytes(b"em0"));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_valid_dns_name_bytes_enforces_label_bounds() {
        let oversized_name = [b'a'; 254];
        assert!(valid_dns_name_bytes(&oversized_name).is_none());

        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        let raw = &buf[..len];
        if let Some(clean_len) = valid_dns_name_bytes(raw) {
            assert!(clean_len >= 1 && clean_len <= len);
            assert_ne!(raw[0], b'.');
            assert_ne!(raw[clean_len - 1], b'.');
        }
    }

    #[kani::proof]
    fn prove_egress_flap_hold_clamped_and_non_wrapping() {
        let prev_flaps: u32 = kani::any();
        let last_flap: u64 = kani::any();
        let now: u64 = kani::any();
        let next = egress::next_flap_count(prev_flaps, last_flap, now);
        assert!(next >= 1);
        let hold = egress::compute_hold_ms(next, now, now);
        assert!(hold >= egress::HOLD_MS);
        assert!(hold <= egress::HOLD_MAX_MS);
    }

    #[kani::proof]
    #[kani::unwind(16)]
    fn prove_is_port_bytes_blocks_virtual_and_jail_ifaces() {
        assert!(!plan::is_port_bytes(b""));
        assert!(!plan::is_port_bytes(b"lo0"));
        assert!(!plan::is_port_bytes(b"epair0a"));
        assert!(!plan::is_port_bytes(b"wg0"));
        assert!(!plan::is_port_bytes(b"pflog0"));

        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        let name = &buf[..len];
        if plan::is_port_bytes(name) {
            assert!(!name.is_empty());
            // Never starts with "lo" alone or "lo<digit>".
            if name.len() >= 2 && name[0] == b'l' && name[1] == b'o' {
                assert!(name.len() > 2 && !name[2].is_ascii_digit());
            }
            if name.len() >= 2 && name[0] == b'w' && name[1] == b'g' {
                assert!(name.len() > 2 && !name[2].is_ascii_digit());
            }
        }
    }
}
