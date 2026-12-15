//! RunLengthDecode.

use super::{ByteSink, Capped};
use crate::{Error, Result};

pub(crate) fn decode_into(data: &[u8], out: &mut impl ByteSink) -> bool {
    let mut i = 0;
    while i < data.len() {
        let n = data[i];
        i += 1;
        match n {
            128 => break,
            0..=127 => {
                let k = (n as usize + 1).min(data.len() - i);
                if !out.extend_slice(&data[i..i + k]) {
                    return false;
                }
                i += k;
            }
            _ => {
                let Some(&b) = data.get(i) else { break };
                i += 1;
                let mut r = 0;
                let run = 257 - n as usize;
                while r < run {
                    if !out.push_byte(b) {
                        return false;
                    }
                    r += 1;
                }
            }
        }
    }
    true
}

pub fn decode(data: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut out = Capped::new(limit, data.len().saturating_mul(2));
    if !decode_into(data, &mut out) {
        return Err(Error::Limit("a stream decoded"));
    }
    Ok(out.v)
}

#[cfg(test)]
mod tests {
    #[test]
    fn runs() {
        assert_eq!(super::decode(&[2, b'a', b'b', b'c', 254, b'x', 128], 99).unwrap(), b"abcxxx");
    }
}
