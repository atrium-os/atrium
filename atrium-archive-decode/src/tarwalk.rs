//! A tar reader with every header bounded (review A0-L3): ustar and GNU
//! headers, GNU long names and links, and pax `path`, `linkpath`, `size`
//! and `mtime`. An extension header past [`EXT_MAX`] stops the walk with
//! words instead of being read into memory, and data is only ever
//! streamed or skipped, never held.

use std::io::{self, Read};

/// A GNU long name or pax header's bytes, at most.
pub const EXT_MAX: u64 = 64 << 10;

const BLOCK: usize = 512;

/// One member's header, with its extensions applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub name: Vec<u8>,
    /// The type flag (`0`, `5`, `2`, ...).
    pub kind: u8,
    pub size: u64,
    pub mode: u32,
    pub mtime: Option<i64>,
    /// GNU `S` or a pax `GNU.sparse.*` record: the data is a sparse map
    /// and pieces, not the file.
    pub sparse: bool,
}

/// Walks a tar stream member by member.
pub struct Walker<R> {
    r: R,
    /// Data bytes of the current member not yet read, then its padding.
    left: u64,
    pad: u64,
    done: bool,
}

impl<R: Read> Walker<R> {
    pub fn new(r: R) -> Walker<R> {
        Walker { r, left: 0, pad: 0, done: false }
    }

    /// The next member, skipping whatever is left of this one. None at the
    /// archive's end (a zero block, or the stream's end on a boundary).
    pub fn next(&mut self) -> io::Result<Option<Head>> {
        if self.done {
            return Ok(None);
        }
        let rest = self.left.saturating_add(self.pad);
        self.discard(rest)?;
        self.left = 0;
        self.pad = 0;
        let mut long_name: Option<Vec<u8>> = None;
        let mut pax: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        // Extension headers come before the member they describe.
        for _ in 0..16 {
            let mut b = [0u8; BLOCK];
            let got = fill(&mut self.r, &mut b)?;
            if got == 0 || b.iter().all(|&x| x == 0) {
                if long_name.is_some() || !pax.is_empty() {
                    return Err(bad("the archive ends inside an item's header"));
                }
                self.done = true;
                return Ok(None);
            }
            if got < BLOCK {
                return Err(bad("the archive is cut short in a header"));
            }
            if !checksum_holds(&b) {
                return Err(bad("an item's header is damaged (its checksum doesn't hold)"));
            }
            let kind = b[156];
            let size = number(&b[124..136]).ok_or_else(|| bad("an item's size is unreadable"))?;
            match kind {
                b'L' | b'K' | b'x' => {
                    if size > EXT_MAX {
                        return Err(bad("an item's header is too large"));
                    }
                    let len = usize::try_from(size).map_err(|_| bad("an item's header is too large"))?;
                    let mut data = vec![0u8; len];
                    if fill(&mut self.r, &mut data)? < len {
                        return Err(bad("the archive is cut short in a header"));
                    }
                    self.discard(padding(size))?;
                    match kind {
                        b'L' => long_name = Some(until_nul(&data).to_vec()),
                        b'x' => pax = pax_records(&data),
                        // A long link name: links are never extracted.
                        _ => {}
                    }
                }
                // A global pax header or anything else the walk doesn't
                // keep: its bytes are skipped, never held.
                b'g' => {
                    self.discard(size.saturating_add(padding(size)))?;
                }
                _ => {
                    let mut name = until_nul(&b[0..100]).to_vec();
                    if &b[257..262] == b"ustar" {
                        let prefix = until_nul(&b[345..500]);
                        if !prefix.is_empty() {
                            let mut p = prefix.to_vec();
                            p.push(b'/');
                            p.extend_from_slice(&name);
                            name = p;
                        }
                    }
                    if let Some(l) = long_name.take() {
                        name = l;
                    }
                    let mut size = size;
                    let mut sparse = kind == b'S';
                    let mut mtime = number(&b[136..148]).and_then(|t| i64::try_from(t).ok());
                    for (k, v) in &pax {
                        match &k[..] {
                            b"path" => name = v.clone(),
                            b"size" => size = parse_dec(v).ok_or_else(|| bad("an item's size is unreadable"))?,
                            b"mtime" => mtime = parse_dec(v.split(|&c| c == b'.').next().unwrap_or(b"")).and_then(|t| i64::try_from(t).ok()),
                            k if k.starts_with(b"GNU.sparse.") => sparse = true,
                            _ => {}
                        }
                    }
                    let mode = number(&b[100..108]).and_then(|m| u32::try_from(m & 0o7777).ok()).unwrap_or(0o644);
                    // Links, devices, folders and FIFOs (1 to 6) carry no
                    // data, whatever they say; every other kind, known or
                    // not, is followed by `size` bytes (review A1-L3).
                    let data = !matches!(kind, b'1'..=b'6');
                    let size_read = if data { size } else { 0 };
                    self.left = size_read;
                    self.pad = padding(size_read);
                    return Ok(Some(Head { name, kind, size: size_read, mode, mtime, sparse }));
                }
            }
        }
        Err(bad("an item has too many extension headers"))
    }

    /// Read this member's data.
    pub fn data(&mut self) -> Data<'_, R> {
        Data { w: self }
    }

    fn discard(&mut self, mut n: u64) -> io::Result<()> {
        let mut buf = [0u8; 8192];
        while n > 0 {
            let want = usize::try_from(n.min(8192)).unwrap_or(8192);
            let got = self.r.read(&mut buf[..want])?;
            if got == 0 {
                return Err(bad("the archive is cut short"));
            }
            n -= got as u64;
        }
        Ok(())
    }
}

/// The current member's data.
pub struct Data<'a, R> {
    w: &'a mut Walker<R>,
}

impl<R: Read> Read for Data<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.w.left == 0 {
            return Ok(0);
        }
        let want = usize::try_from(self.w.left).unwrap_or(usize::MAX).min(buf.len());
        let got = self.w.r.read(&mut buf[..want])?;
        if got == 0 {
            return Err(bad("the archive is cut short"));
        }
        self.w.left -= got as u64;
        Ok(got)
    }
}

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_string())
}

fn fill(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

fn padding(size: u64) -> u64 {
    (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64
}

fn until_nul(b: &[u8]) -> &[u8] {
    b.iter().position(|&c| c == 0).map_or(b, |i| &b[..i])
}

/// A header's checksum, as POSIX (unsigned) or historic tars (signed).
pub fn checksum_holds(b: &[u8; BLOCK]) -> bool {
    let Some(stored) = octal(&b[148..156]) else { return false };
    let unsigned: u64 = b.iter().enumerate().map(|(i, &x)| if (148..156).contains(&i) { 32 } else { u64::from(x) }).sum();
    let signed: i64 = b.iter().enumerate().map(|(i, &x)| if (148..156).contains(&i) { 32 } else { i64::from(x.cast_signed()) }).sum();
    stored == unsigned || i64::try_from(stored).is_ok_and(|s| s == signed)
}

/// An octal field, or GNU's base-256 when the top bit is set.
fn number(f: &[u8]) -> Option<u64> {
    match f.first() {
        Some(&x) if x & 0x80 != 0 => {
            let mut v: u64 = u64::from(x & 0x7f);
            for &c in f.get(1..)? {
                v = v.checked_mul(256)?.checked_add(u64::from(c))?;
            }
            Some(v)
        }
        _ => octal(f),
    }
}

fn octal(f: &[u8]) -> Option<u64> {
    let s = until_nul(f);
    let s: Vec<u8> = s.iter().copied().filter(|&c| c != b' ').collect();
    if s.is_empty() {
        return Some(0);
    }
    let mut v: u64 = 0;
    for c in s {
        if !(b'0'..=b'7').contains(&c) {
            return None;
        }
        v = v.checked_mul(8)?.checked_add(u64::from(c - b'0'))?;
    }
    Some(v)
}

fn parse_dec(v: &[u8]) -> Option<u64> {
    if v.is_empty() || v.len() > 20 {
        return None;
    }
    let mut n: u64 = 0;
    for &c in v {
        if !c.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
    }
    Some(n)
}

/// pax records, `<len> <key>=<value>\n`; malformed ones end the parse.
fn pax_records(mut d: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    while !d.is_empty() && out.len() < 64 {
        let Some(sp) = d.iter().position(|&c| c == b' ') else { break };
        let Some(len) = parse_dec(&d[..sp]).and_then(|l| usize::try_from(l).ok()) else { break };
        let Some(rec) = d.get(..len) else { break };
        let Some(body) = rec.get(sp + 1..len.saturating_sub(1)) else { break };
        if let Some(eq) = body.iter().position(|&c| c == b'=') {
            out.push((body[..eq].to_vec(), body[eq + 1..].to_vec()));
        }
        d = &d[len..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_in_both_encodings() {
        assert_eq!(number(b"0000644\0"), Some(0o644));
        assert_eq!(number(b"      \0 "), Some(0));
        assert_eq!(number(b"12x"), None);
        assert_eq!(number(&[0x80, 0, 0, 0, 0, 0, 0, 1, 0]), Some(256));
        assert_eq!(number(&[0xff; 12]), None, "base-256 past u64 is refused, not wrapped");
    }

    #[test]
    fn pax_records_parse_and_stop_at_damage() {
        let r = pax_records(b"19 path=a/long/one\n11 size=42\n99 broken");
        assert_eq!(r, [(b"path".to_vec(), b"a/long/one".to_vec()), (b"size".to_vec(), b"42".to_vec())]);
        assert!(pax_records(b"0 x").is_empty());
        assert!(pax_records(b"3 =\n").len() <= 1);
    }
}
