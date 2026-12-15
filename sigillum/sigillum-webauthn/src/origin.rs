//! The origin the broker knows, and which RP IDs it may use (WebAuthn L3
//! §5.1.3 step 7 and §5.1.4 step 6: "is a registrable domain suffix of or
//! is equal to"; HTML's definition, which refuses public suffixes).

use crate::DomError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scheme {
    Https,
    /// Only for `localhost` and `*.localhost`, which are secure contexts.
    Http,
}

/// A tuple origin. `host` is lowercase ASCII (IDNs already in punycode, as
/// the courier connected to them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub scheme: Scheme,
    pub host: String,
    /// `None` for the scheme's default port.
    pub port: Option<u16>,
}

fn is_localhost(h: &str) -> bool {
    h == "localhost" || h.ends_with(".localhost")
}

fn parse_port(p: &str) -> Option<u16> {
    let b = p.as_bytes();
    if b.is_empty() || b[0] == b'0' {
        return None;
    }
    let mut val = 0u32;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        val = val * 10 + (c - b'0') as u32;
        if val > u16::MAX as u32 {
            return None;
        }
    }
    Some(val as u16)
}

impl Origin {
    /// Parse a serialized origin (`https://login.example.com`,
    /// `http://localhost:8080`). No path, user info or trailing slash.
    pub fn parse(s: &str) -> Option<Origin> {
        let (scheme, rest) = match s.as_bytes() {
            [b'h', b't', b't', b'p', b's', b':', b'/', b'/', ..] => (Scheme::Https, &s[8..]),
            [b'h', b't', b't', b'p', b':', b'/', b'/', ..] => (Scheme::Http, &s[7..]),
            _ => return None,
        };
        let (host, port) = match rest.as_bytes().iter().rposition(|&b| b == b':') {
            Some(pos) => {
                let p = parse_port(&rest[pos + 1..])?;
                (&rest[..pos], Some(p))
            }
            None => (rest, None),
        };
        if !sigillum_proto::rp::valid_domain(host) {
            return None;
        }
        let default = match scheme {
            Scheme::Https => 443,
            Scheme::Http => 80,
        };
        Some(Origin { scheme, host: host.to_string(), port: port.filter(|p| *p != default) })
    }

    /// The ASCII serialization, for `clientDataJSON.origin`.
    pub fn serialize(&self) -> String {
        let s = match self.scheme {
            Scheme::Https => "https",
            Scheme::Http => "http",
        };
        let mut out = String::with_capacity(s.len() + 3 + self.host.len() + 6);
        out.push_str(s);
        out.push_str("://");
        out.push_str(&self.host);
        if let Some(p) = self.port {
            out.push(':');
            let mut n = p;
            let mut buf = [0u8; 5];
            let mut idx = buf.len();
            while n > 0 {
                idx -= 1;
                buf[idx] = b'0' + (n % 10) as u8;
                n /= 10;
            }
            for &b in &buf[idx..] {
                out.push(b as char);
            }
        }
        out
    }

    /// A secure context: `https`, or `http` on localhost.
    pub fn is_secure(&self) -> bool {
        self.scheme == Scheme::Https || is_localhost(&self.host)
    }

    /// The RP ID for a call from this origin: the one the page asked for, if
    /// it is this origin's to use, else `SecurityError`; the host itself if
    /// it asked for none.
    pub fn rp_id(&self, asked: Option<&str>) -> Result<String, DomError> {
        self.rp_id_checked(asked, is_public_suffix)
    }

    pub(crate) fn rp_id_checked(&self, asked: Option<&str>, public_suffix: impl FnOnce(&str) -> bool) -> Result<String, DomError> {
        if !self.is_secure() || !sigillum_proto::rp::valid_domain(&self.host) {
            return Err(DomError::Security);
        }
        let Some(rp) = asked else { return Ok(self.host.clone()) };
        if !sigillum_proto::rp::valid_domain(rp) {
            return Err(DomError::Security);
        }
        if rp == self.host {
            return Ok(rp.to_string());
        }
        // A registrable suffix: a parent of the host that is not a public
        // suffix (com, co.uk, github.io, and unknown TLDs).
        if self.host.len() > rp.len()
            && self.host.as_bytes()[self.host.len() - rp.len() - 1] == b'.'
            && self.host.ends_with(rp)
            && !public_suffix(rp)
        {
            return Ok(rp.to_string());
        }
        Err(DomError::Security)
    }
}

/// Whether `d` is a public suffix. Unknown TLDs count as suffixes (the
/// list's implicit `*` rule), so they are never an RP ID for a subdomain.
pub fn is_public_suffix(d: &str) -> bool {
    if is_localhost(d) {
        return d == "localhost";
    }
    psl::suffix_str(d) == Some(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(s: &str) -> Origin {
        Origin::parse(s).unwrap()
    }

    #[test]
    fn parses_and_serializes() {
        assert_eq!(o("https://example.com").serialize(), "https://example.com");
        assert_eq!(o("https://example.com:443").serialize(), "https://example.com", "default port dropped");
        assert_eq!(o("https://example.com:8443").serialize(), "https://example.com:8443");
        assert_eq!(o("http://localhost:8080").serialize(), "http://localhost:8080");
        for bad in ["example.com", "ftp://example.com", "https://example.com/", "https://Example.com", "https://u@example.com", "https://example.com:0", "https://example.com:08443", "https://10.0.0.1", "https://example.com:x"] {
            assert!(Origin::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn rp_id_is_the_host_or_a_registrable_suffix() {
        let login = o("https://login.example.com");
        assert_eq!(login.rp_id(None).unwrap(), "login.example.com");
        assert_eq!(login.rp_id(Some("login.example.com")).unwrap(), "login.example.com");
        assert_eq!(login.rp_id(Some("example.com")).unwrap(), "example.com");
        for bad in ["com", "evil.com", "ample.com", "other.example.com", "a.login.example.com", "Example.com", ""] {
            assert_eq!(login.rp_id(Some(bad)), Err(DomError::Security), "{bad}");
        }
        // Public suffixes are never an RP ID for a subdomain.
        assert_eq!(o("https://shop.example.co.uk").rp_id(Some("co.uk")), Err(DomError::Security));
        assert_eq!(o("https://shop.example.co.uk").rp_id(Some("example.co.uk")).unwrap(), "example.co.uk");
        assert_eq!(o("https://alice.github.io").rp_id(Some("github.io")), Err(DomError::Security));
        assert_eq!(o("https://a.b.unknown-tld-xyz").rp_id(Some("unknown-tld-xyz")), Err(DomError::Security));
    }

    #[test]
    fn only_secure_origins() {
        assert_eq!(o("http://example.com").rp_id(None), Err(DomError::Security));
        assert_eq!(o("http://localhost:3000").rp_id(None).unwrap(), "localhost");
        assert_eq!(o("http://app.localhost").rp_id(Some("app.localhost")).unwrap(), "app.localhost");
        // `localhost` is kept a suffix of its own: no parent RP ID for it.
        assert_eq!(o("http://app.localhost").rp_id(Some("localhost")), Err(DomError::Security));
    }

    #[test]
    fn rp_id_rejects_invalid_direct_origin_host() {
        let bad = Origin { scheme: Scheme::Https, host: String::new(), port: None };
        assert_eq!(bad.rp_id(None), Err(DomError::Security));
        let bad_ip = Origin { scheme: Scheme::Https, host: "10.0.0.1".into(), port: None };
        assert_eq!(bad_ip.rp_id(None), Err(DomError::Security));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_origin_parse_normalization() {
        let drop_default: bool = kani::any();
        let s = if drop_default { "https://a:443" } else { "https://a:9" };
        let o = Origin::parse(s).expect("valid origin");
        assert_eq!(o.port, if drop_default { None } else { Some(9) });
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_origin_parse_refusals() {
        let bad_scheme: bool = kani::any();
        let s = if bad_scheme { "ftp://a" } else { "https://a:08" };
        assert!(Origin::parse(s).is_none());
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_origin_secure_context_and_rp_id_fail_closed() {
        let is_https: bool = kani::any();
        let valid_host: bool = kani::any();
        let host = if valid_host { "a" } else { "" };
        let o = Origin {
            scheme: if is_https { Scheme::Https } else { Scheme::Http },
            host: String::from(host),
            port: None,
        };
        assert_eq!(o.is_secure(), is_https);
        let res_none = o.rp_id_checked(None, |_| false);
        assert_eq!(res_none.is_ok(), is_https && valid_host);
    }

    #[kani::proof]
    #[kani::unwind(11)]
    fn prove_origin_localhost_secure_and_suffix_refused() {
        let o = Origin { scheme: Scheme::Http, host: String::from("localhost"), port: None };
        assert!(o.is_secure());
        assert_eq!(o.rp_id_checked(None, |_| false), Ok(String::from("localhost")));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_origin_rp_id_registrable_suffix_vs_public_suffix() {
        let o = Origin { scheme: Scheme::Https, host: String::from("x.a.b"), port: None };
        let is_psl: bool = kani::any();
        let res = o.rp_id_checked(Some("a.b"), |_| is_psl);
        assert_eq!(res.is_ok(), !is_psl);
        assert_eq!(o.rp_id_checked(Some("c.d"), |_| false), Err(DomError::Security));
    }
}
