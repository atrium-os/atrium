//! S/MIME message shapes (RFC 8551 §3.3, §3.5) around a written message:
//! the cryptography is done elsewhere (mail-smime, with a key someone else
//! holds); this only cuts the message and wraps it.

use crate::write::base64;

/// A written message cut into its outer header lines (Date to
/// MIME-Version, each ending CRLF) and its body entity: its `Content-*`
/// header lines, the blank line and the body, exactly as signed or
/// encrypted.
pub fn split(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut end = None;
    let mut k = 0;
    while k + 4 <= bytes.len() {
        if bytes[k] == b'\r'
            && bytes[k + 1] == b'\n'
            && bytes[k + 2] == b'\r'
            && bytes[k + 3] == b'\n'
        {
            end = Some(k);
            break;
        }
        k += 1;
    }
    let end = end?;
    let mut i = 0;
    let mut line_start = true;
    while i < end {
        if line_start {
            if bytes.len() - i >= 13 && bytes[i..i + 13].eq_ignore_ascii_case(b"content-type:") {
                return Some((&bytes[..i], &bytes[i..]));
            }
            line_start = false;
        }
        if bytes[i] == b'\r' && bytes[i + 1] == b'\n' {
            i += 2;
            line_start = true;
        } else {
            i += 1;
        }
    }
    None
}

fn b64_lines(der: &[u8], out: &mut Vec<u8>) {
    let enc = base64(der);
    for chunk in enc.as_bytes().chunks(76) {
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
}

/// `outer` with `entity` signed by `sig` (the DER of a detached CMS
/// signature over `entity`, SHA-256).
pub fn signed(outer: &[u8], entity: &[u8], sig: &[u8], boundary: &str) -> Vec<u8> {
    let mut out = outer.to_vec();
    out.extend_from_slice(format!("Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; micalg=sha-256;\r\n boundary=\"{boundary}\"\r\n\r\nThis is an S/MIME signed message.\r\n\r\n--{boundary}\r\n").as_bytes());
    out.extend_from_slice(entity);
    if !entity.ends_with(b"\r\n") {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"smime.p7s\"\r\n\r\n").as_bytes());
    b64_lines(sig, &mut out);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

/// The entity of a signed message (what [`signed`] made, from Content-Type
/// on), to encrypt as a whole.
pub fn entity_of(bytes: &[u8]) -> Option<&[u8]> {
    split(bytes).map(|(_, e)| e)
}

/// `outer` with an encrypted body: `env`, the DER of CMS enveloped data.
pub fn enveloped(outer: &[u8], env: &[u8]) -> Vec<u8> {
    let mut out = outer.to_vec();
    out.extend_from_slice(b"Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"smime.p7m\"\r\n\r\n");
    b64_lines(env, &mut out);
    out
}

/// Checked budget accounting for folded `Autocrypt-Gossip` headers before
/// allocating base64 output.
pub(crate) fn gossip_fits_budget(
    out_len: usize,
    header_len: usize,
    raw_key_len: usize,
    budget: usize,
) -> Option<usize> {
    let data_len = raw_key_len.div_ceil(3).checked_mul(4)?;
    let fold_overhead = data_len.div_ceil(68).checked_mul(3)?;
    let folded_len = header_len.checked_add(data_len)?.checked_add(fold_overhead)?;
    out_len.checked_add(folded_len).filter(|&n| n <= budget)
}

/// Add visible recipients' Autocrypt gossip to the entity that will be
/// encrypted. Fold the key data so even large certificates fit on the wire.
pub fn autocrypt_gossip<'a>(entity: &[u8], keys: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Vec<u8> {
    const HEADER_BUDGET: usize = 256 << 10;
    let mut out = Vec::new();
    for (addr, key) in keys {
        let Ok(addr) = crate::write::address(addr) else { continue };
        if addr.len() > 254 || key.is_empty() {
            continue;
        }
        let header = format!("Autocrypt-Gossip: addr={addr};\r\n keydata=");
        if gossip_fits_budget(out.len(), header.len(), key.len(), HEADER_BUDGET).is_none() {
            break;
        }
        let data = base64(key);
        out.extend_from_slice(header.as_bytes());
        for (i, chunk) in data.as_bytes().chunks(68).enumerate() {
            if i != 0 {
                out.extend_from_slice(b"\r\n ");
            }
            out.extend_from_slice(chunk);
        }
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(entity);
    out
}

/// `outer` with a PGP/MIME encrypted body (RFC 3156 §4): `armored`, the
/// OpenPGP message, ASCII-armored.
pub fn pgp_encrypted(outer: &[u8], armored: &[u8], boundary: &str) -> Vec<u8> {
    let mut out = outer.to_vec();
    out.extend_from_slice(format!("Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"{boundary}\"\r\n\r\n").as_bytes());
    out.extend_from_slice(format!("This is an OpenPGP/MIME encrypted message (RFC 3156).\r\n--{boundary}\r\nContent-Type: application/pgp-encrypted\r\nContent-Description: PGP/MIME version identification\r\n\r\nVersion: 1\r\n\r\n--{boundary}\r\nContent-Type: application/octet-stream; name=\"encrypted.asc\"\r\nContent-Description: OpenPGP encrypted message\r\nContent-Disposition: inline; filename=\"encrypted.asc\"\r\n\r\n").as_bytes());
    // Armor, with CRLF line ends whatever it came with.
    for line in armored.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_and_wrap() {
        let m = b"Date: x\r\nFrom: a@b.example\r\nMIME-Version: 1.0\r\nContent-Type: text/plain\r\nContent-Transfer-Encoding: 7bit\r\n\r\nHi\r\n";
        let (outer, entity) = split(m).unwrap();
        assert_eq!(outer, b"Date: x\r\nFrom: a@b.example\r\nMIME-Version: 1.0\r\n");
        assert_eq!(entity, b"Content-Type: text/plain\r\nContent-Transfer-Encoding: 7bit\r\n\r\nHi\r\n");
        let s = signed(outer, entity, &[1, 2, 3], "B");
        let text = String::from_utf8(s.clone()).unwrap();
        assert!(text.contains("\r\n--B\r\nContent-Type: text/plain\r\nContent-Transfer-Encoding: 7bit\r\n\r\nHi\r\n\r\n--B\r\nContent-Type: application/pkcs7-signature"), "{text}");
        assert!(text.ends_with("AQID\r\n\r\n--B--\r\n"));
        assert!(entity_of(&s).unwrap().starts_with(b"Content-Type: multipart/signed"));
        // A header block with no Content-Type isn't cut.
        assert!(split(b"Subject: x\r\n\r\nbody").is_none());
        // "Content-Type" only in the body doesn't count.
        assert!(split(b"Subject: x\r\n\r\nContent-Type: y\r\n").is_none());
        let p = String::from_utf8(pgp_encrypted(outer, b"-----BEGIN PGP MESSAGE-----\n\nwV4D\n-----END PGP MESSAGE-----\n", "E")).unwrap();
        assert!(p.contains("Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"E\"\r\n\r\n"), "{p}");
        assert!(p.contains("\r\n--E\r\nContent-Type: application/pgp-encrypted\r\n") && p.contains("Version: 1\r\n"));
        assert!(p.contains("\r\nwV4D\r\n-----END PGP MESSAGE-----\r\n\r\n--E--\r\n"), "{p}");
    }

    #[test]
    fn gossip_budget_rejects_overflow_and_caps_headers() {
        assert_eq!(gossip_fits_budget(0, 32, usize::MAX, 256 << 10), None);
        assert_eq!(gossip_fits_budget(256 << 10, 40, 3, 256 << 10), None);
        assert_eq!(gossip_fits_budget(0, 40, 3, 100), Some(47));
        let big = vec![0xAAu8; 256 << 10];
        let out = autocrypt_gossip(b"BODY", [("a@b.example", big.as_slice())]);
        assert_eq!(out, b"BODY");
    }
}
