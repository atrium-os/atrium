//! Aura's local service protocol (docs/spec/wifi.md §3.4, §3.5).
//!
//! Over Unix stream sockets: `aura-mlme` listens on `mlme.sock` for
//! atrium-net (scan, join, leave, status, and state events back);
//! `aura-keys` listens on `keys.sock` for `aura-mlme` (association
//! details in, authorized/failed out) and for atrium-net (remember, forget,
//! prepare a credential). Each message is one line, at most [`MAX_LINE`]
//! bytes: a verb, then `key=value` fields. Values are printable ASCII
//! without spaces; anything binary (SSIDs, RSNEs, secrets) is hex. Peers
//! are told apart by their uid (getpeereid), never by what they say.

#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod sock;

use std::io::{self, Read, Write};
use zeroize::Zeroize;

/// Room for an 802.1X profile with a CA and a client certificate (hex).
pub const MAX_LINE: usize = 16 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct Line {
    pub verb: String,
    pub fields: Vec<(String, String)>,
}

impl Drop for Line {
    fn drop(&mut self) {
        // Secrets travel as field values: never leave them in freed memory.
        for (_, v) in &mut self.fields {
            v.zeroize();
        }
    }
}

impl std::fmt::Debug for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.verb)?;
        for (k, v) in &self.fields {
            if k == "secret" || k == "handle" {
                write!(f, " {k}=..")?;
            } else {
                write!(f, " {k}={v}")?;
            }
        }
        Ok(())
    }
}

fn token_ok(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic() && b != b'=')
}

fn value_ok(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_graphic())
}

impl Line {
    pub fn new(verb: &str) -> Line {
        Line { verb: verb.into(), fields: Vec::new() }
    }

    pub fn with(mut self, k: &str, v: impl ToString) -> Line {
        self.fields.push((k.into(), v.to_string()));
        self
    }

    pub fn with_hex(self, k: &str, v: &[u8]) -> Line {
        self.with(k, hex(v))
    }

    pub fn get(&self, k: &str) -> Option<&str> {
        self.fields.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str())
    }

    pub fn hex(&self, k: &str) -> Option<Vec<u8>> {
        unhex(self.get(k)?)
    }

    pub fn num<T: std::str::FromStr>(&self, k: &str) -> Option<T> {
        self.get(k)?.parse().ok()
    }

    pub fn mac(&self, k: &str) -> Option<[u8; 6]> {
        parse_mac(self.get(k)?)
    }

    /// Parses one line (without the newline).
    pub fn parse(s: &str) -> Option<Line> {
        if s.len() >= MAX_LINE {
            return None;
        }
        let (verb, tail) = match s.as_bytes().iter().position(|&c| c == b' ') {
            Some(p) => (&s[..p], Some(&s[p + 1..])),
            None => (s, None),
        };
        if !token_ok(verb) {
            return None;
        }
        let mut l = Line::new(verb);
        let Some(mut cur) = tail else {
            return Some(l);
        };
        loop {
            let (f, next) = match cur.as_bytes().iter().position(|&c| c == b' ') {
                Some(p) => (&cur[..p], Some(&cur[p + 1..])),
                None => (cur, None),
            };
            let eq = f.as_bytes().iter().position(|&c| c == b'=')?;
            let k = &f[..eq];
            let v = &f[eq + 1..];
            if !token_ok(k) || !value_ok(v) || l.get(k).is_some() {
                return None;
            }
            l.fields.push((k.into(), v.into()));
            match next {
                Some(n) => cur = n,
                None => break,
            }
        }
        Some(l)
    }

    pub fn encode(&self) -> Option<Vec<u8>> {
        if !token_ok(&self.verb) {
            return None;
        }
        let mut cap = self.verb.len() + 1;
        for (k, v) in &self.fields {
            if !token_ok(k) || !value_ok(v) {
                return None;
            }
            cap = cap.checked_add(k.len() + v.len() + 2)?;
        }
        if cap > MAX_LINE {
            return None;
        }
        let mut s = String::with_capacity(cap);
        s.push_str(&self.verb);
        for (k, v) in &self.fields {
            s.push(' ');
            s.push_str(k);
            s.push('=');
            s.push_str(v);
        }
        s.push('\n');
        Some(s.into_bytes())
    }

    pub fn send(&self, w: &mut impl Write) -> io::Result<()> {
        let b = self.encode().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad line"))?;
        w.write_all(&b)
    }
}

pub fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    if s.is_empty() {
        s.push('-');
    }
    s
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s == "-" {
        return Some(Vec::new());
    }
    let b = s.as_bytes();
    if b.len() % 2 != 0 {
        return None;
    }
    b.chunks_exact(2)
        .map(|c| Some((hex_nibble(c[0])? << 4) | hex_nibble(c[1])?))
        .collect()
}

pub fn fmt_mac(m: &[u8; 6]) -> String {
    m.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut n = 0usize;
    for p in s.as_bytes().split(|&b| b == b':') {
        if n >= 6 {
            return None;
        }
        out[n] = match p {
            [a] => hex_nibble(*a)?,
            [a, b] => (hex_nibble(*a)? << 4) | hex_nibble(*b)?,
            _ => return None,
        };
        n += 1;
    }
    (n == 6).then_some(out)
}

/// Splits a byte stream into lines, bounded: a peer that sends a line
/// longer than [`MAX_LINE`] is cut off.
#[derive(Default)]
pub struct Reader {
    buf: Vec<u8>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.buf.zeroize();
    }
}

pub enum Got {
    Line(Line),
    /// A line that does not parse; the connection may continue.
    Bad,
}

impl Reader {
    /// Reads what is available (non-blocking or blocking stream) and returns
    /// the complete lines. `Err` on EOF, an error, or an over-long line.
    pub fn fill(&mut self, r: &mut impl Read) -> io::Result<Vec<Got>> {
        let mut tmp = [0u8; 2048];
        let n = match r.read(&mut tmp) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            Err(e) => return Err(e),
        };
        self.buf.extend_from_slice(&tmp[..n]);
        tmp.zeroize();
        let mut out = Vec::new();
        while let Some(p) = self.buf.iter().position(|&b| b == b'\n') {
            if p + 1 > MAX_LINE {
                self.buf.zeroize();
                self.buf.clear();
                return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
            }
            let mut l: Vec<u8> = self.buf.drain(..=p).collect();
            let got = std::str::from_utf8(&l[..p]).ok().and_then(Line::parse);
            l.zeroize();
            out.push(got.map(Got::Line).unwrap_or(Got::Bad));
        }
        if self.buf.len() > MAX_LINE {
            self.buf.zeroize();
            self.buf.clear();
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let l = Line::new("assoc").with_hex("ssid", b"aura test").with("bssid", fmt_mac(&[2, 0, 0, 0, 0, 1])).with("akm", 6);
        let b = l.encode().unwrap();
        let p = Line::parse(std::str::from_utf8(&b[..b.len() - 1]).unwrap()).unwrap();
        assert_eq!(p, l);
        assert_eq!(p.hex("ssid").unwrap(), b"aura test");
        assert_eq!(p.mac("bssid").unwrap(), [2, 0, 0, 0, 0, 1]);
        assert_eq!(p.num::<u32>("akm"), Some(6));
        assert!(Line::parse("x a=1 a=2").is_none());
        assert!(Line::parse("x a").is_none());
        assert!(Line::parse("").is_none());
        assert!(Line::new("x").with("k", "has space").encode().is_none());
        assert_eq!(unhex("-").unwrap(), b"");
        assert!(unhex("abc").is_none());
        let mut r = Reader::default();
        let mut src: &[u8] = b"a k=1\nb\nbad line=\xff\n";
        let got = r.fill(&mut src).unwrap();
        assert_eq!(got.len(), 3);
        assert!(matches!(&got[2], Got::Bad));
        let long = vec![b'x'; MAX_LINE + 10];
        let mut r = Reader::default();
        let mut fed = 0;
        while r.fill(&mut &long[fed..]).is_ok() {
            fed += 2048.min(long.len() - fed);
            assert!(fed <= MAX_LINE, "a line past MAX_LINE is refused");
        }
        assert!(fed + 2048 > MAX_LINE, "refused only past MAX_LINE: {fed}");
    }

    #[test]
    fn overlong_terminated_line_is_rejected() {
        let over = format!("{} k=1", "v".repeat(MAX_LINE));
        assert!(Line::parse(&over).is_none());
        let mut r = Reader::default();
        let chunk = vec![b'v'; MAX_LINE];
        let mut pos = 0;
        while pos < chunk.len() {
            let got = r.fill(&mut &chunk[pos..]).unwrap();
            assert!(got.is_empty());
            pos += 2048.min(chunk.len() - pos);
        }
        let err = r.fill(&mut &b" k=1\n"[..]).err().expect("overlong line with newline must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn unhex_and_parse_mac_reject_plus_sign() {
        assert!(unhex("+a").is_none());
        assert!(parse_mac("+2:00:00:00:00:01").is_none());
        assert_eq!(parse_mac("02:aa:bb:cc:dd:ee"), Some([0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    const OVER_BYTES: [u8; MAX_LINE] = [b'a'; MAX_LINE];
    const OVER_LINE: &str = match std::str::from_utf8(&OVER_BYTES) {
        Ok(s) => s,
        Err(_) => "",
    };

    #[kani::proof]
    #[allow(unsafe_code)]
    fn token_and_value_reject_control_and_spaces() {
        let b: u8 = kani::any();
        kani::assume(b < 0x80);
        let s_bytes = [b'a', b, b'b'];
        // SAFETY: every byte in s_bytes is ASCII (< 0x80).
        let st = unsafe { std::str::from_utf8_unchecked(&s_bytes) };
        if !b.is_ascii_graphic() {
            assert!(!token_ok(st));
            assert!(!value_ok(st));
        }
        if b == b'=' {
            assert!(!token_ok(st));
        }
        assert!(!token_ok(""));
        assert!(value_ok(""));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    #[allow(unsafe_code)]
    fn line_encode_decode_roundtrip() {
        let val: u8 = kani::any();
        kani::assume(val < 0x80);
        let valb = [val];
        // SAFETY: val is ASCII (< 0x80).
        let vals = unsafe { std::str::from_utf8_unchecked(&valb) };
        let l = Line { verb: String::from("v"), fields: vec![(String::from("k"), String::from(vals))] };
        match l.encode() {
            Some(bytes) => {
                assert!(val.is_ascii_graphic());
                assert!(bytes.len() <= MAX_LINE);
                assert_eq!(bytes.last().copied(), Some(b'\n'));
                assert_eq!(&bytes[..4], b"v k=");
                assert_eq!(bytes[4], val);
            }
            None => {
                assert!(!val.is_ascii_graphic());
            }
        }
    }

    #[kani::proof]
    fn line_parse_rejects_overlong() {
        assert_eq!(OVER_LINE.len(), MAX_LINE);
        assert!(Line::parse(OVER_LINE).is_none());
    }

    #[kani::proof]
    #[allow(unsafe_code)]
    fn unhex_bounds_and_plus_rejected() {
        let a: u8 = kani::any();
        let b: u8 = kani::any();
        kani::assume(a < 0x80 && b < 0x80);
        let bytes = [a, b];
        // SAFETY: a and b are ASCII (< 0x80).
        let s = unsafe { std::str::from_utf8_unchecked(&bytes) };
        match unhex(s) {
            Some(out) => {
                assert_eq!(out.len(), 1);
                assert!(a.is_ascii_hexdigit() && b.is_ascii_hexdigit());
            }
            None => {
                assert!(!(a.is_ascii_hexdigit() && b.is_ascii_hexdigit()));
            }
        }
    }
}
