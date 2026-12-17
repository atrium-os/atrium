//! Resolving a media URL against the document's (RFC 3986 §5.2, the cases a
//! document writes), for the Navigator's fetcher. Only `https` and `http`
//! are fetched; anything else is refused.

/// Longest URL handed to the fetcher.
pub const URL_MAX: usize = 4096;

fn has_control_bytes(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == 0x7f {
            return true;
        }
        i += 1;
    }
    false
}

fn is_http_or_https_scheme_bytes(bytes: &[u8]) -> bool {
    let matches_lower = |target: &[u8]| {
        if bytes.len() != target.len() {
            return false;
        }
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i].to_ascii_lowercase() != target[i] {
                return false;
            }
            i += 1;
        }
        true
    };
    matches_lower(b"http") || matches_lower(b"https")
}

fn is_valid_net_authority_bytes(net: &[u8]) -> bool {
    !net.is_empty() && net[0] != b'/' && !has_control_bytes(net)
}

/// `reference` against `base` (an absolute `http(s)` URL), fragment dropped.
pub fn resolve(base: &str, reference: &str) -> Option<String> {
    if has_control_bytes(base.as_bytes()) {
        return None;
    }
    let r = reference.trim();
    let r = r.split('#').next().unwrap_or("");
    if r.is_empty() || has_control_bytes(r.as_bytes()) { return None }
    let (scheme, rest) = base.split_once("://")?;
    if !matches!(scheme, "https" | "http") { return None }
    let host_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = (&rest[..host_end], &rest[host_end..]);
    if authority.is_empty() { return None }
    let out = if let Some((s, srest)) = r.split_once(':').filter(|(s, _)| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) && !r.starts_with('/')) {
        if !is_http_or_https_scheme_bytes(s.as_bytes()) { return None }
        let net = srest.strip_prefix("//")?;
        if !is_valid_net_authority_bytes(net.as_bytes()) { return None }
        r.to_string()
    } else if let Some(net) = r.strip_prefix("//") {
        if !is_valid_net_authority_bytes(net.as_bytes()) { return None }
        format!("{scheme}://{net}")
    } else if r.starts_with('/') {
        format!("{scheme}://{authority}{}", normalize(r))
    } else if r.starts_with('?') {
        let p = path.split('?').next().unwrap_or("");
        format!("{scheme}://{authority}{}{r}", if p.is_empty() { "/" } else { p })
    } else {
        let p = path.split('?').next().unwrap_or("");
        let dir = &p[..p.rfind('/').map(|i| i + 1).unwrap_or(0)];
        let dir = if dir.is_empty() { "/" } else { dir };
        format!("{scheme}://{authority}{}", normalize(&format!("{dir}{r}")))
    };
    (out.len() <= URL_MAX).then_some(out)
}

/// Remove `.` and `..` segments.
fn normalize(path: &str) -> String {
    let (p, q) = match path.split_once('?') { Some((p, q)) => (p, Some(q)), None => (path, None) };
    let mut out: Vec<&str> = vec![];
    let segs: Vec<&str> = p.split('/').collect();
    for (i, s) in segs.iter().enumerate() {
        match *s {
            "." => { if i + 1 == segs.len() { out.push("") } }
            ".." => { if out.len() > 1 { out.pop(); } if i + 1 == segs.len() { out.push("") } }
            s => out.push(s),
        }
    }
    let mut s = out.join("/");
    if !s.starts_with('/') { s.insert(0, '/') }
    if let Some(q) = q { s.push('?'); s.push_str(q) }
    s
}

#[cfg(test)]
mod tests {
    use super::resolve;
    #[test]
    fn resolves_what_documents_write() {
        let b = "https://en.wikipedia.org/wiki/Page?x=1";
        assert_eq!(resolve(b, "//upload.wikimedia.org/a.webm").as_deref(), Some("https://upload.wikimedia.org/a.webm"));
        assert_eq!(resolve(b, "/static/v.mp4").as_deref(), Some("https://en.wikipedia.org/static/v.mp4"));
        assert_eq!(resolve(b, "v.mp4").as_deref(), Some("https://en.wikipedia.org/wiki/v.mp4"));
        assert_eq!(resolve(b, "../a/./b.webm#t=3").as_deref(), Some("https://en.wikipedia.org/a/b.webm"));
        assert_eq!(resolve(b, "https://cdn.test/x.mp4").as_deref(), Some("https://cdn.test/x.mp4"));
        assert_eq!(resolve(b, "javascript:alert(1)"), None);
        assert_eq!(resolve(b, "file:///etc/passwd"), None);
        assert_eq!(resolve(b, "data:video/mp4;base64,AAAA"), None);
        assert_eq!(resolve(b, ""), None);
        assert_eq!(resolve("about:blank", "a.mp4"), None);
    }

    mod w25_tests {
        use super::super::*;

        #[test]
        fn rejects_control_bytes_empty_authorities_and_opaque_http() {
            let base = "https://cdn.example/video/index.html";
            assert_eq!(resolve("https://bad\r\n.example/a", "clip.mp4"), None);
            assert_eq!(resolve(base, "//"), None);
            assert_eq!(resolve(base, "///etc/passwd"), None);
            assert_eq!(resolve(base, "https:evil"), None);
            assert_eq!(resolve(base, "https://"), None);
            assert_eq!(resolve(base, "https:///bad"), None);
            assert_eq!(
                resolve(base, &format!("https://cdn.example/{}", "a".repeat(URL_MAX))),
                None
            );
            assert_eq!(
                resolve(base, "HTTPS://cdn.example/v.mp4").as_deref(),
                Some("HTTPS://cdn.example/v.mp4")
            );
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn media_url_has_control_bytes_exact() {
        let raw: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        let slice = &raw[..len];
        if !has_control_bytes(slice) {
            let mut i = 0usize;
            while i < len {
                assert!(slice[i] >= 0x20 && slice[i] != 0x7f);
                i += 1;
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn media_url_http_scheme_check_exact() {
        assert!(is_http_or_https_scheme_bytes(b"http"));
        assert!(is_http_or_https_scheme_bytes(b"HTTPS"));
        assert!(!is_http_or_https_scheme_bytes(b"ftp"));
        let raw: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if is_http_or_https_scheme_bytes(&raw[..len]) {
            assert!(len == 4 || len == 5);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn media_url_net_authority_rejects_empty_slash_and_ctrl() {
        let raw: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        let slice = &raw[..len];
        if is_valid_net_authority_bytes(slice) {
            assert!(!slice.is_empty() && slice[0] != b'/');
            assert!(!has_control_bytes(slice));
        }
    }
}
