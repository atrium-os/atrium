//! The arena DOM and the HTML parser, shared.
//!
//! ★★ EXTRACTED SO THERE IS EXACTLY ONE OF EACH. The converter parses a
//! document; the backend re-parses the document the converter serialized into
//! a recording. If those were two parsers they would eventually disagree
//! about the same bytes — and a disagreement between the thing that produced
//! an artifact and the thing that renders it is not a bug you find by
//! testing either one.
//!
//! This is the same argument the converter already applies internally: its
//! `innerHTML` setter goes through the real parser rather than a second
//! hand-rolled one, for exactly this reason. Extracting it makes the rule
//! hold across crates rather than only within one.
//!
//! ★ THE PROFILE IS HERE TOO, AND I SAID IT WOULD NOT BE.
//!
//! When this crate was split out it carried a line claiming it "deliberately
//! contains no policy: no ceilings, no profile". That was wrong, and the
//! distinction it missed is worth keeping:
//!
//!   - The Document Profile's ceilings are a CONTRACT. They are normative in
//!     the spec, and both sides must read the same numbers from the same
//!     place — a converter that emits a document its renderer will refuse has
//!     produced nothing. That is the parser argument again, applied to a
//!     different shared fact, so `profile` lives here.
//!   - What to DO about a document outside the profile is policy, and that
//!     stays with each side. The converter reports violations while it still
//!     holds the document and can say which one; the backend refuses to
//!     render it. Neither decision belongs in this crate.
//!
//! So the rule is not "no policy" but "no DECISIONS": shared facts here,
//! shared measurements here, and every choice made by the crate that has to
//! live with it.

pub mod dom;
pub mod media;
pub mod natural;
pub mod parse;
pub mod profile;

pub use dom::{Dom, Handle, Kind, Node};
pub use parse::{parse, parse_fragment};

#[cfg(test)]
mod w14_tests {
    use super::*;

    #[test]
    fn island_url_and_profile_ceiling_guards() {
        assert!(!media::island_url_bytes_allowed(b""));
        assert!(!media::island_url_bytes_allowed(b"javascript:alert(1)"));
        assert!(!media::island_url_bytes_allowed(b"JaVaScRiPt:alert(1)"));
        assert!(!media::island_url_bytes_allowed(b"data:text/html,hi"));
        assert!(!media::island_url_bytes_allowed(b"https://user@example.com/v"));
        assert!(!media::island_url_bytes_allowed(b"//user@example.com/v"));
        assert!(!media::island_url_bytes_allowed(b"https://example.com\\path"));
        assert!(media::island_url_bytes_allowed(b"https://example.com/embed/1"));
        assert!(media::island_url_bytes_allowed(b"//example.com/embed/1"));
        assert!(media::island_url_bytes_allowed(b"/local/video"));

        assert_eq!(profile::checked_decoded_image_bytes(16_385, 1), None);
        assert_eq!(profile::checked_decoded_image_bytes(16_384, 16_384), None);
        assert_eq!(profile::checked_decoded_image_bytes(8_192, 8_192), Some(256 * 1024 * 1024));
        assert_eq!(profile::checked_decoded_image_bytes(0, 16_384), Some(0));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    #[kani::unwind(2)]
    fn prove_island_url_rejects_empty_and_oversize_early() {
        assert!(!media::island_url_bytes_allowed(b""));
        let oversize = [b'a'; media::ISLAND_URL_MAX + 1];
        assert!(!media::island_url_bytes_allowed(&oversize));
    }

    #[kani::proof]
    #[kani::unwind(16)]
    fn prove_island_url_rejects_unsafe_bytes_and_schemes() {
        assert!(!media::island_url_bytes_allowed(b"javascript:1"));
        assert!(!media::island_url_bytes_allowed(b"JaVaScRiPt:1"));
        assert!(!media::island_url_bytes_allowed(b"data:text/html"));
        assert!(!media::island_url_bytes_allowed(b"blob:foo"));
        assert!(!media::island_url_bytes_allowed(b"file:///x"));

        let mut buf = *b"https://a.b/cd";
        let pos: usize = kani::any();
        kani::assume(pos < buf.len());
        let byte: u8 = kani::any();
        buf[pos] = byte;
        let allowed = media::island_url_bytes_allowed(&buf);
        if byte.is_ascii_control() || byte.is_ascii_whitespace() || byte == b'\\' {
            assert!(!allowed);
        }
        if byte == b'@' && (8..=10).contains(&pos) {
            assert!(!allowed);
        }
    }

    #[kani::proof]
    fn prove_checked_decoded_image_bytes_respects_ceilings() {
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        match profile::checked_decoded_image_bytes(w, h) {
            Some(bytes) => {
                assert!(w <= profile::MAX_IMAGE_DIMENSION);
                assert!(h <= profile::MAX_IMAGE_DIMENSION);
                assert!(bytes <= profile::MAX_DECODED_IMAGE_BYTES);
            }
            None => {
                let over_dim = w > profile::MAX_IMAGE_DIMENSION || h > profile::MAX_IMAGE_DIMENSION;
                let over_mem = (w as u64).saturating_mul(h as u64).saturating_mul(4)
                    > profile::MAX_DECODED_IMAGE_BYTES as u64;
                assert!(over_dim || over_mem);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_authority_bytes_ok_rejects_empty_and_at() {
        let buf: [u8; 6] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let s = &buf[..len];
        let mut auth_end = len;
        let mut saw_at = false;
        let mut i = 0usize;
        while i < 6 {
            if i < len {
                let b = buf[i];
                if auth_end == len && (b == b'/' || b == b'?' || b == b'#') {
                    auth_end = i;
                }
                if i < auth_end && b == b'@' {
                    saw_at = true;
                }
            }
            i += 1;
        }
        assert_eq!(media::authority_bytes_ok(s), auth_end > 0 && !saw_at);
    }
}
