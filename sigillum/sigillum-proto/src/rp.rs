//! RP ID syntax, shared by sigillumd and the WebAuthn client. The *origin*
//! check (is this RP ID allowed for the page's origin) is the web broker's
//! (`sigillum-webauthn`, sigillum.md §9.1). Here: is it a well-formed domain.

/// A lowercase DNS name: 1–253 bytes, labels of 1–63 `[a-z0-9-]` not
/// starting or ending with `-`, and not an IP address (WebAuthn RP IDs are
/// domains). `localhost` is allowed for development RPs.
pub fn valid_domain(s: &str) -> bool {
    valid_domain_with_caps(s, 253, 63)
}

pub(crate) fn valid_domain_with_caps(s: &str, max_total: usize, max_label: usize) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > max_total || b[b.len() - 1] == b'.' {
        return false;
    }
    let mut last: &[u8] = b"";
    for l in b.split(|&c| c == b'.') {
        if l.is_empty() || l.len() > max_label || l[0] == b'-' || l[l.len() - 1] == b'-' {
            return false;
        }
        if !l.iter().all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-') {
            return false;
        }
        last = l;
    }
    // The last label of an IPv4 literal is all digits; no TLD is.
    !last.iter().all(|&c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains() {
        for ok in ["example.com", "login.example.co.uk", "localhost", "xn--bcher-kva.example", "a-b.c"] {
            assert!(valid_domain(ok), "{ok}");
        }
        for bad in ["", "Example.com", "example.com.", "-a.com", "a-.com", "a..com", "10.0.0.1", "exa mple.com", "app:x/y", &"a".repeat(64), "évil.com"] {
            assert!(!valid_domain(bad), "{bad}");
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_valid_domain_invariants() {
        let candidates = ["", "a", "1.2", "-a.b", "a..b", "a.b", "a-.b", "A.b"];
        let idx: usize = kani::any();
        kani::assume(idx < candidates.len());
        let s = candidates[idx];
        let ok = valid_domain(s);
        assert_eq!(ok, matches!(idx, 1 | 5));
        if ok {
            assert!(!s.is_empty());
            assert!(!s.ends_with('.'));
            assert!(!s.starts_with('-'));
            assert!(!s.ends_with('-'));
            assert!(s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.'));
            assert!(s.bytes().any(|b| !b.is_ascii_digit()));
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_valid_domain_length_cap() {
        let max_total: usize = kani::any();
        let max_label: usize = kani::any();
        kani::assume(max_total <= 6 && max_label <= 6);
        assert_eq!(valid_domain_with_caps("ab.c", max_total, max_label), max_total >= 4 && max_label >= 2);
        const OVER_254: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(OVER_254.len(), 254);
        assert!(!valid_domain(OVER_254));
    }
}
