//! Just enough HTTP/1.1 for a gateway (vpn.md §9.2): requests we write,
//! and response heads and bodies read with fixed caps. Bodies by
//! `Content-Length` or chunked; nothing else (no compression asked for).

/// The largest response head.
pub const MAX_HEAD: usize = 16 * 1024;
pub const MAX_HEADERS: usize = 96;
/// The largest body read (a config-auth document and a little).
pub const MAX_BODY: usize = crate::xml::MAX_DOC;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub status: u16,
    /// Names lower-cased, values trimmed, in order (repeats kept).
    pub headers: Vec<(String, String)>,
}

impl Head {
    pub fn get(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }

    pub fn all<'a>(&'a self, k: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers.iter().filter(move |(n, _)| n == k).map(|(_, v)| v.as_str())
    }

    /// A cookie the response sets, by name (`Set-Cookie: name=value; ...`).
    /// An empty value or `deleted` means the gateway cleared it.
    pub fn set_cookie(&self, name: &str) -> Option<&str> {
        self.all("set-cookie").filter_map(|c| c.split(';').next()).filter_map(|kv| kv.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    TooLarge,
    Syntax(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::TooLarge => f.write_str("response too large"),
            Error::Syntax(s) => write!(f, "HTTP: {s}"),
        }
    }
}

/// A request head: `METHOD path`, `Host`, our fixed headers, then `extra`.
pub fn request(method: &str, path: &str, host: &str, extra: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut s = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: {}\r\nAccept: */*\r\nAccept-Encoding: identity\r\n", crate::USER_AGENT);
    for (k, v) in extra {
        s.push_str(k);
        s.push_str(": ");
        s.push_str(v);
        s.push_str("\r\n");
    }
    if !body.is_empty() || method == "POST" {
        s.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    s.push_str("\r\n");
    let mut b = s.into_bytes();
    b.extend_from_slice(body);
    b
}

fn find_byte(b: &[u8], needle: u8) -> Option<usize> {
    let mut i = 0;
    while i < b.len() {
        if b[i] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_crlf(b: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i] == b'\r' && b[i + 1] == b'\n' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_status_line(status: &str) -> Result<u16, Error> {
    let b = status.as_bytes();
    let sp1 = find_byte(b, b' ').ok_or(Error::Syntax("not HTTP/1.x"))?;
    let v = &status[..sp1];
    if v != "HTTP/1.1" && v != "HTTP/1.0" {
        return Err(Error::Syntax("not HTTP/1.x"));
    }
    let rest = &status[sp1 + 1..];
    let code_str = match find_byte(rest.as_bytes(), b' ') {
        Some(sp2) => &rest[..sp2],
        None => rest,
    };
    if code_str.len() != 3 {
        return Err(Error::Syntax("bad status"));
    }
    code_str
        .parse::<u16>()
        .map_err(|_| Error::Syntax("bad status"))
}

fn parse_header_line(l: &str) -> Result<(&str, &str), Error> {
    let colon = find_byte(l.as_bytes(), b':').ok_or(Error::Syntax("bad header"))?;
    let k = &l[..colon];
    let v = &l[colon + 1..];
    if k.is_empty()
        || k.bytes()
            .any(|c| !(c.is_ascii_alphanumeric() || c == b'-' || c == b'_'))
    {
        return Err(Error::Syntax("bad header name"));
    }
    if v.bytes().any(|c| c < 0x20 && c != b'\t') {
        return Err(Error::Syntax("control byte in header"));
    }
    Ok((k, v.trim_ascii()))
}

fn parse_chunk_header(buf: &[u8]) -> Result<Option<(usize, usize)>, Error> {
    // The size line, extensions included, at most MAX_CHUNK_LINE
    // bytes: refused the same however the stream splits it.
    let Some(e) = find_crlf(buf) else {
        return if buf.len() >= MAX_CHUNK_LINE + 2 {
            Err(Error::Syntax("bad chunk size"))
        } else {
            Ok(None)
        };
    };
    if e > MAX_CHUNK_LINE {
        return Err(Error::Syntax("bad chunk size"));
    }
    let line = std::str::from_utf8(&buf[..e]).map_err(|_| Error::Syntax("bad chunk size"))?;
    let before_semi = match find_byte(line.as_bytes(), b';') {
        Some(p) => &line[..p],
        None => line,
    };
    let hex = before_semi.trim_ascii();
    if hex.is_empty() || hex.len() > 8 {
        return Err(Error::Syntax("bad chunk size"));
    }
    let n = usize::from_str_radix(hex, 16).map_err(|_| Error::Syntax("bad chunk size"))?;
    Ok(Some((n, e + 2)))
}

/// The head, if `buf` holds all of it: it and the bytes it took.
pub fn head(buf: &[u8]) -> Result<Option<(Head, usize)>, Error> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if buf.len() > MAX_HEAD { Err(Error::TooLarge) } else { Ok(None) };
    };
    if end + 4 > MAX_HEAD {
        return Err(Error::TooLarge);
    }
    let text = std::str::from_utf8(&buf[..end]).map_err(|_| Error::Syntax("not text"))?;
    let mut lines = text.split("\r\n");
    let status = lines.next().ok_or(Error::Syntax("no status"))?;
    let code = parse_status_line(status)?;
    let mut headers = Vec::new();
    for l in lines {
        if headers.len() >= MAX_HEADERS {
            return Err(Error::TooLarge);
        }
        let (k, v) = parse_header_line(l)?;
        headers.push((k.to_ascii_lowercase(), v.trim().to_string()));
    }
    Ok(Some((Head { status: code, headers }, end + 4)))
}

/// The longest chunk-size line taken (size and extensions).
const MAX_CHUNK_LINE: usize = 256;

/// The body after `h`, if `buf` (what followed the head) holds all of it:
/// the body and the bytes it took. A response with neither length nor
/// chunking has none (we never read to close).
pub fn body(h: &Head, buf: &[u8]) -> Result<Option<(Vec<u8>, usize)>, Error> {
    if h.get("transfer-encoding").is_some_and(|t| t.eq_ignore_ascii_case("chunked")) {
        let mut out = Vec::new();
        let mut i = 0;
        loop {
            let Some((n, line_len)) = parse_chunk_header(&buf[i..])? else {
                return Ok(None);
            };
            if n > MAX_BODY - out.len() {
                return Err(Error::TooLarge);
            }
            let start = i + line_len;
            if n == 0 {
                // No trailers accepted: the final CRLF.
                return match buf.get(start..start + 2) {
                    None => Ok(None),
                    Some(b"\r\n") => Ok(Some((out, start + 2))),
                    Some(_) => Err(Error::Syntax("trailers")),
                };
            }
            if buf.len() - start < n + 2 {
                return Ok(None);
            }
            out.extend_from_slice(&buf[start..start + n]);
            if &buf[start + n..start + n + 2] != b"\r\n" {
                return Err(Error::Syntax("bad chunk end"));
            }
            i = start + n + 2;
        }
    }
    let n = match h.get("content-length") {
        Some(v) => v.parse::<usize>().map_err(|_| Error::Syntax("bad length"))?,
        None => 0,
    };
    if n > MAX_BODY {
        return Err(Error::TooLarge);
    }
    if buf.len() < n {
        return Ok(None);
    }
    Ok(Some((buf[..n].to_vec(), n)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads_and_bodies() {
        let r = b"HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nSet-Cookie: webvpn=abc; Secure\r\nSet-Cookie: webvpnc=; expires=x\r\nContent-Length: 5\r\n\r\nhello+more";
        let (h, n) = head(r).unwrap().unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(h.set_cookie("webvpn"), Some("abc"));
        assert_eq!(h.set_cookie("webvpnc"), Some(""));
        let (b, m) = body(&h, &r[n..]).unwrap().unwrap();
        assert_eq!((b.as_slice(), m), (&b"hello"[..], 5));
        assert_eq!(head(b"HTTP/1.1 200 OK\r\n").unwrap(), None);
        let c = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x\r\nde\r\n0\r\n\r\n";
        let (h, n) = head(c).unwrap().unwrap();
        assert_eq!(body(&h, &c[n..]).unwrap().unwrap().0, b"abcde");
        assert_eq!(body(&h, &c[n..c.len() - 1]).unwrap(), None);
    }

    #[test]
    fn refuses() {
        assert!(head(b"FOO 200 OK\r\n\r\n").is_err());
        assert!(head(b"HTTP/1.1 2000 OK\r\n\r\n").is_err());
        assert!(head(b"HTTP/1.1 200 OK\r\nBad Header: x\r\n\r\n").is_err());
        assert!(head(&vec![b'a'; MAX_HEAD + 1]).is_err());
        let h = Head { status: 200, headers: vec![("content-length".into(), (MAX_BODY + 1).to_string())] };
        assert_eq!(body(&h, b""), Err(Error::TooLarge));
        let h = Head { status: 200, headers: vec![("transfer-encoding".into(), "chunked".into())] };
        assert!(body(&h, b"zz\r\n").is_err());
        assert!(body(&h, b"ffffffff\r\n").is_err());
    }

    #[test]
    fn a_long_chunk_line_is_refused_however_it_arrives() {
        // Found by the http fuzz target: a long extension was taken whole
        // but refused when the stream split it.
        let h = Head { status: 200, headers: vec![("transfer-encoding".into(), "chunked".into())] };
        let line = format!("5;{}\r\nhello\r\n0\r\n\r\n", "x".repeat(MAX_CHUNK_LINE));
        assert!(body(&h, line.as_bytes()).is_err());
        assert!(body(&h, &line.as_bytes()[..MAX_CHUNK_LINE + 2]).is_err());
        let ok = format!("5;{}\r\nhello\r\n0\r\n\r\n", "x".repeat(MAX_CHUNK_LINE - 2));
        assert_eq!(body(&h, ok.as_bytes()).unwrap().unwrap().0, b"hello");
        for k in 0..ok.len() {
            assert!(matches!(body(&h, &ok.as_bytes()[..k]), Ok(None)), "{k}");
        }
    }

    #[test]
    fn chunked_body_rejects_max_body_overflow_without_wrapping() {
        let h = Head { status: 200, headers: vec![("transfer-encoding".into(), "chunked".into())] };
        let first_len = MAX_BODY;
        let mut wire = format!("{first_len:x}\r\n").into_bytes();
        wire.resize(wire.len() + first_len, b'a');
        wire.extend_from_slice(b"\r\n1\r\nb\r\n0\r\n\r\n");
        assert_eq!(body(&h, &wire), Err(Error::TooLarge));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(16)]
    fn prove_http_status_line_no_panic() {
        let suffix: [u8; 5] = kani::any();
        for &b in &suffix {
            kani::assume(b < 0x80);
        }
        let slen: usize = kani::any();
        kani::assume(slen <= suffix.len());
        let mut buf = [0u8; 14];
        buf[..9].copy_from_slice(b"HTTP/1.1 ");
        buf[9..9 + slen].copy_from_slice(&suffix[..slen]);
        // SAFETY: all bytes are < 0x80.
        let s = unsafe { std::str::from_utf8_unchecked(&buf[..9 + slen]) };
        if let Ok(code) = parse_status_line(s) {
            assert!(code < 1000);
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_http_header_line_no_panic() {
        let raw: [u8; 6] = kani::any();
        for &b in &raw {
            kani::assume(b < 0x80);
        }
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        // SAFETY: all bytes are < 0x80.
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };

        if let Ok((k, v)) = parse_header_line(s) {
            assert!(!k.is_empty());
            assert!(!v.bytes().any(|c| c < 0x20 && c != b'\t'));
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_http_chunk_header_no_panic() {
        let raw: [u8; 5] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());

        if let Ok(Some((n, line_len))) = parse_chunk_header(&raw[..len]) {
            assert!(line_len >= 2 && line_len <= MAX_CHUNK_LINE + 2);
            assert!(line_len <= len);
            assert!(n <= 0xffff_ffff);
        }
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_http_body_content_length_bounds() {
        let len_bytes: [u8; 6] = kani::any();
        for &b in &len_bytes {
            kani::assume(b < 0x80);
        }
        let cl_len: usize = kani::any();
        kani::assume(cl_len <= len_bytes.len());
        // SAFETY: all bytes are < 0x80.
        let cl = unsafe { std::str::from_utf8_unchecked(&len_bytes[..cl_len]) }.to_string();
        let h = Head {
            status: 200,
            headers: vec![("content-length".into(), cl)],
        };

        let raw: [u8; 10] = kani::any();
        let blen: usize = kani::any();
        kani::assume(blen <= raw.len());

        if let Ok(Some((decoded, consumed))) = body(&h, &raw[..blen]) {
            assert!(consumed <= blen);
            assert_eq!(decoded.len(), consumed);
            assert!(decoded.len() <= MAX_BODY);
        }
    }
}
