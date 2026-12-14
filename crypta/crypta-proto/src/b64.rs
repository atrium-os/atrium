//! Standard base64 (RFC 4648 §4, with padding): how WireGuard writes keys.

const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

#[inline]
fn decode_char(ch: u8) -> Option<u32> {
    match ch {
        b'A'..=b'Z' => Some(u32::from(ch - b'A')),
        b'a'..=b'z' => Some(u32::from(ch - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(ch - b'0') + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

pub fn encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// A WireGuard key: exactly 44 characters, one `=` of padding, 32 bytes,
/// and canonical (the last character's two spare bits zero), so one key has
/// one spelling.
pub fn key(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 44 || b[43] != b'=' {
        return None;
    }
    let mut out = [0u8; 32];
    let mut n: u32 = 0;
    let mut bits = 0;
    let mut k = 0;
    for &ch in &b[..43] {
        let v = decode_char(ch)?;
        n = (n << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out[k] = (n >> bits) as u8;
            k += 1;
            n &= (1 << bits) - 1;
        }
    }
    // 43 characters carry 258 bits: 256 of key, 2 that must be zero.
    (k == 32 && bits == 2 && n == 0).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip_and_only_canonical_ones_parse() {
        let k: [u8; 32] = std::array::from_fn(|i| (i * 37 + 11) as u8);
        let s = encode(&k);
        assert_eq!(s.len(), 44);
        assert_eq!(key(&s), Some(k));
        // The same bits with a spare bit set: not a key.
        let mut bad = s.clone().into_bytes();
        let last = A.iter().position(|&a| a == bad[42]).unwrap();
        bad[42] = A[last | 1];
        if bad[42] != s.as_bytes()[42] {
            assert_eq!(key(std::str::from_utf8(&bad).unwrap()), None);
        }
        assert_eq!(key(""), None);
        assert_eq!(key(&s[..43]), None);
        assert_eq!(key(&format!("{}=", &s[..43].replace('A', "*"))), if s[..43].contains('A') { None } else { Some(k) });
    }
}

/// Any standard base64 (padding optional, no whitespace inside): a PEM
/// body's lines joined, for one.
pub fn decode(s: &str) -> Option<Vec<u8>> {
    let mut b = s.as_bytes();
    while b.last() == Some(&b'=') {
        b = &b[..b.len() - 1];
    }
    let mut out = Vec::with_capacity(b.len() * 3 / 4);
    let (mut n, mut bits) = (0u32, 0);
    for &ch in b {
        n = (n << 6) | decode_char(ch)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((n >> bits) as u8);
            n &= (1 << bits) - 1;
        }
    }
    (bits < 6).then_some(out)
}

#[cfg(test)]
mod decode_tests {
    #[test]
    fn round_trips() {
        for n in 0..40 {
            let b: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(super::decode(&super::encode(&b)), Some(b));
        }
        assert_eq!(super::decode("a b"), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(46)]
    fn prove_b64_key_no_panic_and_rejects_bad_shape() {
        // Length != 44 is rejected immediately without entering the decode loop.
        let short_len: usize = kani::any();
        kani::assume(short_len <= 4);
        let short_raw: [u8; 4] = kani::any();
        for &b in &short_raw {
            kani::assume(b < 0x80);
        }
        // SAFETY: all bytes are < 0x80.
        let short_s = unsafe { std::str::from_utf8_unchecked(&short_raw[..short_len]) };
        assert!(key(short_s).is_none());

        // 44-byte key with symbolic last data char (index 42, where spare bits
        // live) and symbolic padding char (index 43): exercises alphabet lookup,
        // padding check, and spare-bit canonical check without heap allocation.
        let mut buf = [b'A'; 44];
        let c42: u8 = kani::any();
        let c43: u8 = kani::any();
        kani::assume(c42 < 0x80 && c43 < 0x80);
        buf[42] = c42;
        buf[43] = c43;
        // SAFETY: all bytes are < 0x80.
        let s = unsafe { std::str::from_utf8_unchecked(&buf) };
        let res = key(s);
        if c43 != b'=' {
            assert!(res.is_none());
        } else if let Some(v) = decode_char(c42) {
            if (v & 0x03) != 0 {
                assert!(res.is_none());
            } else {
                assert!(res.is_some());
            }
        } else {
            assert!(res.is_none());
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_b64_decode_no_panic() {
        let sym: [u8; 4] = kani::any();
        for &b in &sym {
            kani::assume(b < 0x80);
        }
        let len: usize = kani::any();
        kani::assume(len <= sym.len());
        // SAFETY: all bytes are < 0x80.
        let s = unsafe { std::str::from_utf8_unchecked(&sym[..len]) };
        if let Some(out) = decode(s) {
            assert!(out.len() <= (len * 3) / 4);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_b64_encode_no_panic_and_length() {
        let raw: [u8; 3] = kani::any();
        let enc = encode(&raw);
        assert_eq!(enc.len(), 4);
    }
}
