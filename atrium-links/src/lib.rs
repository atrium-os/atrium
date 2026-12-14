//! Which links may be opened in apps (docs/spec/opening-links.md).
//!
//! - [`declarable`]: a scheme an app may list in `[[links]]` (§4.1).
//! - [`never_taken`]: schemes no app takes and Monstrator refuses (§4.2).
//! - [`check`]: what Monstrator does to a link before anything else (§3.3):
//!   bounded, no control or direction characters, a scheme that may be
//!   handed on, and what its sheet shows of it.
//!
//! Portcullisd checks the scheme and matches the serialized authority when
//! a persona VPN crossing requires a broker verdict ([`may_leave_vpn`]).

/// The longest link handed on.
pub const MAX_URL: usize = 8192;
/// Most schemes one app may declare.
pub const MAX_SCHEMES: usize = 16;
/// The longest scheme name.
pub const MAX_SCHEME: usize = 32;
/// The Navigator's schemes: declared only with `navigator-broker` (D5).
pub const WEB: &[&str] = &["http", "https"];
/// Opens an installed app by its id (§4.3).
pub const APP: &str = "atrium-app";

/// `[a-z][a-z0-9+.-]*`, at most [`MAX_SCHEME`] bytes.
pub fn valid_scheme(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= MAX_SCHEME
        && b[0].is_ascii_lowercase()
        && b.iter().all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'+' | b'.' | b'-'))
}

/// A scheme no app ever takes: commands, local or shared files, the
/// browser's own, Windows' (`ms-*`), and Atrium's internal ones.
pub fn never_taken(s: &str) -> bool {
    let b = s.as_bytes();
    if b.get(..3).is_some_and(|p| p.eq_ignore_ascii_case(b"ms-"))
        || b.get(..8).is_some_and(|p| p.eq_ignore_ascii_case(b"x-atrium"))
    {
        return true;
    }
    if b.len() > 16 {
        return false;
    }
    let mut low = [0u8; 16];
    for (dst, &src) in low.iter_mut().zip(b) {
        *dst = src.to_ascii_lowercase();
    }
    matches!(
        &low[..b.len()],
        b"file" | b"javascript" | b"data" | b"vbscript" | b"about" | b"blob" | b"filesystem"
            | b"jar" | b"view-source" | b"shell" | b"chrome" | b"resource" | b"moz-extension"
            | b"chrome-extension" | b"livescript" | b"jscript" | b"wyciwyg" | b"res" | b"ftp"
            | b"smb" | b"nfs" | b"afp" | b"sftp" | b"ssh" | b"telnet" | b"atrium-consent"
            | b"atrium-doc"
    )
}

/// Whether an app may declare `s` in `[[links]]` (boolean predicate).
pub fn is_declarable(s: &str) -> bool {
    valid_scheme(s) && !never_taken(s) && s != APP
}

/// Whether an app may declare `s` in `[[links]]`; `Err` says why not.
/// [`WEB`] schemes are allowed here; the manifest check limits them to the
/// Navigator, and `atrium-app` to nobody (it names apps, it isn't taken).
pub fn declarable(s: &str) -> Result<(), String> {
    if !valid_scheme(s) {
        return Err(format!("{s:?}: a scheme is a lowercase letter, then letters, digits, + . or -, at most {MAX_SCHEME}"));
    }
    if never_taken(s) {
        return Err(format!("{s:?}: links of this kind are never opened in an app"));
    }
    if s == APP {
        return Err(format!("{APP}: opens apps; no app takes it"));
    }
    Ok(())
}

/// Whether `url` begins with `scheme:` (ASCII case ignored): the only look
/// portcullisd takes at a link.
pub fn starts_with_scheme(url: &str, scheme: &str) -> bool {
    let (b, s) = (url.as_bytes(), scheme.as_bytes());
    !s.is_empty() && !s.contains(&b':') && b.len() > s.len() && b[s.len()] == b':' && b[..s.len()].eq_ignore_ascii_case(s)
}

/// Characters a link may never carry: controls, and the ones that turn
/// text around or hide (bidi controls, zero-width, BOM).
fn hidden(c: char) -> bool {
    c.is_control()
        || c.is_whitespace()
        || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}' | '\u{061C}')
}

/// A link that passed [`check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// As it will be handed on (the parser's form: lowercase scheme,
    /// ASCII host).
    pub url: String,
    pub scheme: String,
    /// For `atrium-app:` links, the app's id.
    pub app: Option<String>,
    /// What a sheet shows: the scheme and the host, or for a link without
    /// one (`mailto:`) the scheme and the start of the rest.
    pub shown: String,
}

/// The longest part of a host-less link a sheet shows.
const SHOWN_REST: usize = 64;

/// Whether `id` is a valid reverse-DNS app id for `atrium-app://`.
pub fn valid_app_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b.contains(&b'.')
        && b.split(|&c| c == b'.').all(|p| !p.is_empty() && p.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-'))
}

/// Check `text` as a link to hand on (§3.3, §4.2).
pub fn check(text: &str) -> Result<Link, String> {
    if text.len() > MAX_URL {
        return Err(format!("a link over {} KiB", MAX_URL / 1024));
    }
    if text.chars().any(hidden) {
        return Err("a link with control, space or hidden characters".into());
    }
    let u = url::Url::parse(text).map_err(|e| format!("not a link: {e}"))?;
    let scheme = u.scheme().to_string();
    if !valid_scheme(&scheme) || never_taken(&scheme) {
        return Err(format!("{scheme}: links of this kind are never opened in an app"));
    }
    if u.username() != "" || u.password().is_some() {
        return Err("a link with a name or password in it".into());
    }
    let app = if scheme == APP {
        let id = u.host_str().unwrap_or_default().to_string();
        if !valid_app_id(&id) || u.port().is_some() || !matches!(u.path(), "" | "/") || u.query().is_some() || u.fragment().is_some() {
            return Err("atrium-app: links name an app (atrium-app://org.example.app) and nothing else".into());
        }
        Some(id)
    } else {
        None
    };
    let shown = match u.host_str() {
        Some(h) if !h.is_empty() => format!("{scheme}://{}", shown_host(h)),
        _ => {
            let rest = u.path().split('?').next().unwrap_or_default();
            let mut r: String = rest.chars().take(SHOWN_REST).collect();
            if rest.chars().count() > SHOWN_REST {
                r.push('…');
            }
            format!("{scheme}:{r}")
        }
    };
    if u.as_str().len() > MAX_URL {
        return Err(format!("a link over {} KiB", MAX_URL / 1024));
    }
    Ok(Link { url: u.into(), scheme, app, shown })
}

/// A host as shown: its own letters when every label is Latin script (or
/// plain ASCII), else the ASCII (`xn--`) form, so a look-alike made of
/// another script's letters never passes for a Latin name (§3.3).
pub fn shown_host(ascii: &str) -> String {
    let (uni, res) = idna::domain_to_unicode(ascii);
    if res.is_err() {
        return ascii.to_string();
    }
    let latin = |c: char| c.is_ascii() || matches!(c as u32, 0xC0..=0x24F if c != '×' && c != '÷');
    if uni.split('.').all(|l| l.chars().all(latin)) {
        uni
    } else {
        ascii.to_string()
    }
}

/// Whether `b` is canonical dotted-quad IPv4 (`0..=255` per octet, no leading zeros).
fn is_canonical_ipv4(b: &[u8]) -> bool {
    let mut count = 0usize;
    for part in b.split(|&c| c == b'.') {
        count += 1;
        if count > 4 || part.is_empty() || part.len() > 3 {
            return false;
        }
        if part.len() > 1 && part[0] == b'0' {
            return false;
        }
        let mut val = 0u16;
        for &d in part {
            if !d.is_ascii_digit() {
                return false;
            }
            val = val * 10 + (d - b'0') as u16;
        }
        if val > 255 {
            return false;
        }
    }
    count == 4
}

enum VpnTarget<'a> {
    Deny,
    AllowNoHost,
    Authority(&'a str),
}

fn classify_vpn_target<'a>(url: &'a str, scheme: &str) -> VpnTarget<'a> {
    if !valid_scheme(scheme) || never_taken(scheme) {
        return VpnTarget::Deny;
    }
    let Some(rest) = url.strip_prefix(scheme).and_then(|s| s.strip_prefix(':')) else {
        return VpnTarget::Deny;
    };
    if scheme == APP {
        return VpnTarget::AllowNoHost; // The app starts without a URL.
    }
    let Some(tail) = rest.strip_prefix("//") else {
        return if !WEB.contains(&scheme) && !rest.contains('\\') {
            VpnTarget::AllowNoHost
        } else {
            VpnTarget::Deny
        };
    };
    let authority = match tail.as_bytes().iter().position(|b| matches!(b, b'/' | b'?' | b'#')) {
        Some(i) => &tail[..i],
        None => tail,
    };
    if authority.as_bytes().iter().any(|b| matches!(b, b'@' | b'\\' | b'%')) {
        return VpnTarget::Deny;
    }
    VpnTarget::Authority(authority)
}

fn valid_port(b: &[u8]) -> bool {
    if b.is_empty() {
        return false;
    }
    let mut val = 0u32;
    for &d in b {
        if !d.is_ascii_digit() {
            return false;
        }
        val = val * 10 + (d - b'0') as u32;
        if val > u16::MAX as u32 {
            return false;
        }
    }
    true
}

fn parse_non_v6_authority(authority: &str) -> Option<&str> {
    let pos = authority.as_bytes().iter().position(|&b| b == b':').unwrap_or(authority.len());
    let (name, suffix) = authority.split_at(pos);
    let host = name.strip_suffix('.').unwrap_or(name);
    if host.is_empty() || host.len() > 253 || !host.as_bytes().split(|&b| b == b'.').all(|label|
        !label.is_empty() && label.len() <= 63 && !label.starts_with(b"-") && !label.ends_with(b"-")
        && label.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')) { return None }
    // Special-scheme URL parsers interpret a numeric final label as
    // legacy IPv4 syntax. Only canonical dotted IPv4 may take that path.
    let last = host.as_bytes().rsplit(|&b| b == b'.').next().unwrap_or(b"");
    let numeric_hex = last.len() >= 2
        && last[..2].eq_ignore_ascii_case(b"0x")
        && last[2..].iter().all(|b| b.is_ascii_hexdigit());
    if (last.iter().all(|b| b.is_ascii_digit()) || numeric_hex) && !is_canonical_ipv4(host.as_bytes()) {
        return None;
    }
    if !suffix.is_empty() && !suffix.strip_prefix(':').is_some_and(|p| valid_port(p.as_bytes())) {
        return None;
    }
    Some(host)
}

/// Match the authority of Monstrator's serialized URL. Accept only the
/// unambiguous wire form here; URL normalization belongs in its jail.
pub fn may_leave_vpn(url: &str, scheme: &str, clear: impl FnOnce(&str) -> bool) -> bool {
    let authority = match classify_vpn_target(url, scheme) {
        VpnTarget::Deny => return false,
        VpnTarget::AllowNoHost => return true,
        VpnTarget::Authority(a) => a,
    };
    let host = if let Some(v6) = authority.strip_prefix('[') {
        let Some((host, suffix)) = v6.split_once(']') else { return false };
        if host.parse::<std::net::Ipv6Addr>().is_err() { return false }
        if !suffix.is_empty() && !suffix.strip_prefix(':').is_some_and(|p| valid_port(p.as_bytes())) { return false }
        host
    } else {
        let Some(host) = parse_non_v6_authority(authority) else { return false };
        host
    };
    clear(&host.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vpn_verdict_covers_the_delivered_authority() {
        assert!(may_leave_vpn("https://WWW.example.:443/a?x=other", "https", |h| h == "www.example"));
        assert!(!may_leave_vpn("https://outside.example/a", "https", |_| false));
        for u in ["https:host", "https://safe.test@work.test/", "https://host%2fother/", "https://127.1/", "https://safe.test:99999/"] {
            assert!(!may_leave_vpn(u, "https", |_| true), "{u}");
        }
        assert!(may_leave_vpn("https://[::ffff:10.0.0.1]/", "https", |h| h == "::ffff:10.0.0.1"));
        assert!(may_leave_vpn("mailto:ana@example.com", "mailto", |_| panic!("no network host")));
        assert!(may_leave_vpn("atrium-app://org.example.notes", "atrium-app", |_| false));
        // Positive-control fail-closed checks: invalid, uppercase, never_taken, or mismatched URL/scheme.
        assert!(!may_leave_vpn("HTTPS:host", "HTTPS", |_| true));
        assert!(!may_leave_vpn("javascript:alert(1)", "javascript", |_| true));
        assert!(!may_leave_vpn("file:/etc/passwd", "file", |_| true));
        assert!(!may_leave_vpn(":host", "", |_| true));
        assert!(!may_leave_vpn("https://outside.example/", "atrium-app", |_| true));
        assert!(!starts_with_scheme(":foo", ""));
        assert!(check("atrium-app://org.example.notes:8080").is_err());
    }

    #[test]
    fn schemes() {
        assert!(declarable("mailto").is_ok());
        assert!(declarable("org.example.notes").is_ok());
        assert!(declarable("https").is_ok(), "the manifest check limits it");
        for s in ["file", "javascript", "JavaScript", "data", "ms-settings", "about", "atrium-app", "x-atrium-y", "", "1abc", "a b", "Mailto", &"a".repeat(33)] {
            assert!(declarable(s).is_err(), "{s:?}");
        }
        assert!(starts_with_scheme("MailTo:a@b", "mailto"));
        assert!(!starts_with_scheme("mailto", "mailto"));
        assert!(!starts_with_scheme("mailtox:a", "mailto"));
    }

    #[test]
    fn links_checked() {
        let l = check("mailto:ana@example.org?subject=Hi").unwrap();
        assert_eq!((l.scheme.as_str(), l.shown.as_str(), l.app), ("mailto", "mailto:ana@example.org", None));
        let l = check("HTTPS://Example.ORG/a?b#c").unwrap();
        assert_eq!((l.scheme.as_str(), l.shown.as_str()), ("https", "https://example.org"));
        let l = check("atrium-app://org.example.notes").unwrap();
        assert_eq!(l.app.as_deref(), Some("org.example.notes"));
        for bad in [
            "javascript:alert(1)", "file:///etc/passwd", "data:text/html,x", "ms-settings:x",
            "mailto:a@b\nbcc:c@d", "mailto:a@b\u{202E}gro", "https://user:pw@example.org/",
            "atrium-app://org.example.notes/../x", "atrium-app://notes", "not a link", "https://a b/",
        ] {
            assert!(check(bad).is_err(), "{bad:?}");
        }
        assert!(check(&format!("mailto:{}", "a".repeat(MAX_URL))).is_err());
        let long = check(&format!("mailto:{}@example.org", "a".repeat(100))).unwrap();
        assert!(long.shown.ends_with('…') && long.shown.chars().count() == "mailto:".len() + SHOWN_REST + 1);
    }

    #[test]
    fn look_alike_hosts_are_shown_in_ascii() {
        // Latin with accents: its own letters.
        assert_eq!(check("https://bücher.example/").unwrap().shown, "https://bücher.example");
        // Cyrillic letters that look Latin ("аpple"): the xn-- form.
        let s = check("https://\u{0430}pple.com/").unwrap().shown;
        assert!(s.starts_with("https://xn--"), "{s}");
        // A whole label in another script: also the ASCII form.
        assert!(check("https://пример.рф/").unwrap().shown.contains("xn--"));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(36)]
    fn prove_valid_scheme_bounds() {
        let mut raw = [b'a'; 34];
        raw[0] = kani::any();
        raw[1] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: every byte in raw[..len] is ASCII (< 0x80).
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        let valid = valid_scheme(s);
        if len == 0 || len > MAX_SCHEME {
            assert!(!valid);
        }
        if valid {
            assert!(s.as_bytes()[0].is_ascii_lowercase());
            assert!(s.len() <= MAX_SCHEME);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_scheme_classification_fails_closed() {
        let raw: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: every byte in raw[..len] is ASCII (< 0x80).
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };

        let valid = valid_scheme(s);
        let never = never_taken(s);
        let decl = is_declarable(s);
        assert_eq!(decl, valid && !never && s != APP);
        if decl {
            assert!(!s.starts_with("ms-"));
            assert!(!s.starts_with("x-atrium"));
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_never_taken_short_and_prefixes() {
        let raw: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: every byte in raw[..len] is ASCII (< 0x80).
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };

        let res = never_taken(s);
        if len >= 3 && raw[..3].eq_ignore_ascii_case(b"ms-") {
            assert!(res);
        }
        if raw[..len].eq_ignore_ascii_case(b"file") || raw[..len].eq_ignore_ascii_case(b"data") {
            assert!(res);
        }
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_never_taken_long_schemes() {
        let cases = [
            "javascript",
            "JavaScript",
            "atrium-doc",
            "Atrium-Consent",
            "x-atrium",
            "X-ATRIUM-foo",
            "atrium-app",
            "mailto",
        ];
        let idx: usize = kani::any();
        kani::assume(idx < cases.len());
        let s = cases[idx];
        let res = never_taken(s);
        if idx < 6 {
            assert!(res);
            assert!(!is_declarable(s));
        } else {
            assert!(!res);
            assert_eq!(is_declarable(s), s != APP);
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_starts_with_scheme_fails_closed() {
        let u_raw: [u8; 8] = kani::any();
        let u_len: usize = kani::any();
        kani::assume(u_len <= u_raw.len());
        for &b in &u_raw[..u_len] {
            kani::assume(b < 0x80);
        }
        let s_raw: [u8; 6] = kani::any();
        let s_len: usize = kani::any();
        kani::assume(s_len <= s_raw.len());
        for &b in &s_raw[..s_len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: every byte in both slices is ASCII (< 0x80).
        let (u, s) = unsafe {
            (
                std::str::from_utf8_unchecked(&u_raw[..u_len]),
                std::str::from_utf8_unchecked(&s_raw[..s_len]),
            )
        };

        let matched = starts_with_scheme(u, s);
        if s.is_empty() || s.contains(':') || u.len() <= s.len() {
            assert!(!matched);
        }
        if matched {
            assert_eq!(u.as_bytes()[s.len()], b':');
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_valid_app_id_fails_closed() {
        let id_raw: [u8; 3] = kani::any();
        let id_len: usize = kani::any();
        kani::assume(id_len <= id_raw.len());
        for &b in &id_raw[..id_len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: every byte in id_raw[..id_len] is ASCII (< 0x80).
        let id = unsafe { std::str::from_utf8_unchecked(&id_raw[..id_len]) };
        if valid_app_id(id) {
            assert_eq!(id.len(), 3);
            assert_eq!(id.as_bytes()[1], b'.');
            assert!(id.as_bytes()[0] != b'.' && id.as_bytes()[2] != b'.');
        }
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn prove_may_leave_vpn_rejects_bad_scheme() {
        let cases = [
            ("HTTPS:a", "HTTPS"),
            ("javascript:a", "javascript"),
            ("file:a", "file"),
            ("ms-x:a", "ms-x"),
            ("x-atrium:a", "x-atrium"),
            (":a", ""),
            ("https://a", "atrium-app"),
        ];
        let idx: usize = kani::any();
        kani::assume(idx < cases.len());
        let (url, scheme) = cases[idx];
        assert!(matches!(classify_vpn_target(url, scheme), VpnTarget::Deny));
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_may_leave_vpn_non_authority_fails_closed() {
        let tail_raw: [u8; 2] = kani::any();
        let tail_len: usize = kani::any();
        kani::assume(tail_len <= tail_raw.len());
        for &b in &tail_raw[..tail_len] {
            kani::assume(b < 0x80 && b != b'/');
        }
        let is_mailto: bool = kani::any();
        let with_colon: bool = kani::any();
        if !with_colon && tail_len > 0 {
            kani::assume(tail_raw[0] != b':');
        }
        let mut buf = [0u8; 10];
        let scheme = if is_mailto { "mailto" } else { "https" };
        buf[..scheme.len()].copy_from_slice(scheme.as_bytes());
        let mut pos = scheme.len();
        if with_colon {
            buf[pos] = b':';
            pos += 1;
        }
        buf[pos..pos + tail_len].copy_from_slice(&tail_raw[..tail_len]);
        // SAFETY: ASCII bytes only.
        let url = unsafe { std::str::from_utf8_unchecked(&buf[..pos + tail_len]) };
        let target = classify_vpn_target(url, scheme);
        if !with_colon || !is_mailto || tail_raw[..tail_len].contains(&b'\\') {
            assert!(matches!(target, VpnTarget::Deny));
        } else {
            assert!(matches!(target, VpnTarget::AllowNoHost));
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_may_leave_vpn_authority_fails_closed() {
        let auth_raw: [u8; 3] = kani::any();
        let auth_len: usize = kani::any();
        kani::assume(auth_len <= auth_raw.len());
        for &b in &auth_raw[..auth_len] {
            kani::assume(b < 0x80 && b != b'[');
        }

        let mut buf = [0u8; 11];
        buf[..8].copy_from_slice(b"https://");
        buf[8..8 + auth_len].copy_from_slice(&auth_raw[..auth_len]);
        // SAFETY: ASCII bytes only.
        let url = unsafe { std::str::from_utf8_unchecked(&buf[..8 + auth_len]) };

        match classify_vpn_target(url, "https") {
            VpnTarget::Deny => {
                assert!(auth_raw[..auth_len].iter().any(|b| matches!(b, b'@' | b'\\' | b'%')));
            }
            VpnTarget::Authority(a) => {
                assert!(!a.as_bytes().iter().any(|b| matches!(b, b'@' | b'\\' | b'%')));
            }
            VpnTarget::AllowNoHost => unreachable!("https:// always requires an authority"),
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_may_leave_vpn_non_v6_authority_bounds() {
        let b0: u8 = kani::any();
        kani::assume(b0 < 0x80);
        let buf = [b0];
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        // SAFETY: ASCII bytes only.
        let a = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        if let Some(host) = parse_non_v6_authority(a) {
            assert_eq!(host.len(), 1);
            assert!(host.as_bytes()[0].is_ascii_alphabetic());
        }
        assert_eq!(parse_non_v6_authority("a.b:443"), Some("a.b"));
        assert!(parse_non_v6_authority("-a").is_none());
        assert!(parse_non_v6_authority("a-").is_none());
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_may_leave_vpn_legacy_ip_and_ipv4_bounds() {
        let raw: [u8; 5] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: ASCII bytes only.
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        assert!(!is_canonical_ipv4(s.as_bytes()));
        assert!(is_canonical_ipv4(b"127.0.0.1"));
        assert!(!is_canonical_ipv4(b"127.01.0.1"));
        assert!(!is_canonical_ipv4(b"256.0.0.1"));
        assert!(parse_non_v6_authority("127.1").is_none());
        assert!(parse_non_v6_authority("0x7f.1").is_none());
        assert!(parse_non_v6_authority("a:99999").is_none());
        assert!(parse_non_v6_authority("a:").is_none());
    }
}
