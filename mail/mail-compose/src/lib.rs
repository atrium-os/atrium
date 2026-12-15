//! Mail's message writer (docs/spec/mail.md §9).
//!
//! - [`write`]: an RFC 5322 message from a [`Draft`]: folded headers,
//!   RFC 2047 encoded words for names and subjects, plain text (and an
//!   HTML alternative), attachments, a fresh Message-ID. No `User-Agent`,
//!   no time zone (dates are UTC), no Bcc header: nothing the message
//!   doesn't need.
//! - [`reply`]: the recipients, subject, threading headers and quote of a
//!   reply, reply-all or forward, from what the parse jail checked.
//! - [`mailto`]: a `mailto:` link (RFC 6068) as fields to show, never to
//!   send on its own (§9.1).
//!
//! Everything a person types that ends up in a header is cleaned of line
//! breaks and control characters first, so no field can add a header.

pub mod mailto;
pub mod quote;
pub mod reply;
pub mod smime;
pub mod write;

pub use write::{write, write_draft, Attachment, Draft, Error, Mailbox, Stamp, Written};

#[cfg(kani)]
mod verification {
    #[kani::proof]
    #[kani::unwind(14)]
    fn prove_safe_link_blocks_dangerous_schemes() {
        let buf: [u8; 12] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        if crate::quote::is_safe_link_bytes(slice) {
            let mut s = 0;
            while s < len && slice[s].is_ascii_whitespace() {
                s += 1;
            }
            assert!(len - s >= 7);
            let first = slice[s] | 0x20;
            assert!(first == b'h' || first == b'm');
        }
    }

    #[kani::proof]
    fn prove_gossip_fits_budget_never_overflows_or_exceeds() {
        let out_len: usize = kani::any();
        let header_len: usize = kani::any();
        let raw_key_len: usize = kani::any();
        let budget: usize = kani::any();
        if let Some(total) = crate::smime::gossip_fits_budget(out_len, header_len, raw_key_len, budget) {
            assert!(total <= budget);
            assert!(total >= out_len);
            assert!(total >= header_len);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_msg_id_inner_rejects_crlf_and_angles() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let s = &buf[..len];
        if crate::write::valid_msg_id_inner_bytes(s) {
            let mut has_at = false;
            let mut i = 0;
            while i < len {
                let b = s[i];
                if b == b'@' {
                    has_at = true;
                }
                assert!((0x21..=0x7e).contains(&b));
                assert!(b != b'\r' && b != b'\n' && b != b'<' && b != b'>');
                i += 1;
            }
            assert!(has_at);
        }
    }

    #[kani::proof]
    fn prove_civil_from_unix_fields_in_range() {
        let t: i64 = kani::any();
        kani::assume((-62_135_596_800..=253_402_300_799).contains(&t));
        let (y, m, d, wd, hh, mm, ss) = crate::write::civil_from_unix(t);
        assert!((1..=9999).contains(&y));
        assert!((1..=12).contains(&m));
        assert!((1..=31).contains(&d));
        assert!(wd <= 6);
        assert!(hh <= 23);
        assert!(mm <= 59);
        assert!(ss <= 59);
    }
}
