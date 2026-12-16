#![deny(clippy::undocumented_unsafe_blocks)]

//! Arca's courier (arca.md §5): the only process that sends a bearer
//! secret over the network, and only to the one endpoint in its label.
//!
//! - [`schema`]: the fixed binary request the client sends, and the reply.
//! - [`send`]: one request in §5's order: connect through the fetch rules,
//!   TLS to the bound host, then ask Arca, attach, send, strip
//!   `Set-Cookie` into records, mask echoes, wipe. Redirects come back to
//!   the client and are never followed.
//! - [`vault`]: arcad's courier ops.

pub mod mail;
pub mod mail_filter;
pub mod oauth;
pub mod schema;
pub mod send;
pub mod vault;

#[cfg(test)]
mod w15_tests {
    use super::*;

    #[test]
    fn port_body_total_and_header_guards() {
        assert_eq!(schema::parse_u16_port_bytes(b"1"), Some(1));
        assert_eq!(schema::parse_u16_port_bytes(b"443"), Some(443));
        assert_eq!(schema::parse_u16_port_bytes(b"65535"), Some(65535));
        assert_eq!(schema::parse_u16_port_bytes(b"0"), None);
        assert_eq!(schema::parse_u16_port_bytes(b"0443"), None);
        assert_eq!(schema::parse_u16_port_bytes(b"65536"), None);
        assert_eq!(schema::parse_u16_port_bytes(b"99999"), None);

        assert_eq!(schema::checked_body_total(schema::BODY_MAX, 1), None);
        assert_eq!(schema::checked_body_total(10, usize::MAX), None);
        assert_eq!(schema::checked_body_total(10, 5), Some(15));

        assert!(!schema::header_value(b"foo\r\nbar"));
        assert!(!schema::header_value(b" leading"));
        assert!(schema::header_value(b"application/json"));
        assert!(!schema::uri_bytes(b"/a?b", true));
        assert!(!schema::uri_bytes(b"/a#frag", false));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_checked_body_total_bounds_and_no_wrap() {
        let cur: usize = kani::any();
        let seg: usize = kani::any();
        match schema::checked_body_total(cur, seg) {
            Some(total) => {
                assert!(total >= cur && total <= schema::BODY_MAX);
                assert_eq!(total - cur, seg);
            }
            None => {
                assert!(cur.checked_add(seg).is_none_or(|n| n > schema::BODY_MAX));
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_parse_u16_port_bytes_exact() {
        let buf: [u8; 6] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let s = &buf[..len];
        if let Some(port) = schema::parse_u16_port_bytes(s) {
            assert!(len >= 1 && len <= 5);
            assert!(buf[0] >= b'1' && buf[0] <= b'9');
            assert!(port >= 1);
            for i in 0..6 {
                if i < len {
                    assert!(buf[i].is_ascii_digit());
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_header_value_and_uri_bytes_reject_controls() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let s = &buf[..len];
        if schema::header_value(s) {
            assert!(len >= 1);
            assert!(buf[0] != b' ' && buf[len - 1] != b' ');
            for i in 0..8 {
                if i < len {
                    assert!((0x20..=0x7e).contains(&buf[i]));
                }
            }
        }
        if schema::uri_bytes(s, true) {
            for i in 0..8 {
                if i < len {
                    assert!((0x21..=0x7e).contains(&buf[i]));
                    assert!(buf[i] != b'#' && buf[i] != b'?');
                }
            }
        }
    }
}
