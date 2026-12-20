//! The keyed hash behind the self-check words: SipHash-1-3 over whole
//! words (review finding C-K1).
//!
//! A check word must not give the key away. The first version mixed the
//! key in with steps that can each be undone, so one leaked check word
//! with its address and birth stamp gave the key back. SipHash is a
//! keyed pseudo-random function: knowing outputs for known inputs does
//! not give the key or the output for another input. It is used here as
//! designed, with a 128-bit key and the reduced round counts 1 and 3
//! that hash tables use, which is a weaker margin than the 2 and 4 of
//! the original and is the trade for doing it on every link followed.

/// The key, drawn once at boot. It is never printed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Keys {
    k0: u64,
    k1: u64,
}

impl core::fmt::Debug for Keys {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Keys(hidden)")
    }
}

impl Keys {
    /// Keys from 128 bits of boot entropy.
    #[must_use]
    pub const fn new(k0: u64, k1: u64) -> Keys {
        Keys { k0, k1 }
    }

    /// The check word for `words`. Never 0, so zeroed memory never
    /// carries a valid one.
    pub(crate) fn check<const N: usize>(self, words: [u64; N]) -> u64 {
        sip(self.k0, self.k1, 1, 3, &words) | 1
    }
}

const fn round(v: [u64; 4]) -> [u64; 4] {
    let [mut v0, mut v1, mut v2, mut v3] = v;
    v0 = v0.wrapping_add(v1);
    v1 = v1.rotate_left(13) ^ v0;
    v0 = v0.rotate_left(32);
    v2 = v2.wrapping_add(v3);
    v3 = v3.rotate_left(16) ^ v2;
    v0 = v0.wrapping_add(v3);
    v3 = v3.rotate_left(21) ^ v0;
    v2 = v2.wrapping_add(v1);
    v1 = v1.rotate_left(17) ^ v2;
    v2 = v2.rotate_left(32);
    [v0, v1, v2, v3]
}

const fn rounds(mut v: [u64; 4], mut n: u32) -> [u64; 4] {
    while n > 0 {
        v = round(v);
        n = n.saturating_sub(1);
    }
    v
}

/// SipHash with `c` compression and `d` finalization rounds of a
/// message of little-endian 64-bit words.
fn sip(k0: u64, k1: u64, c: u32, d: u32, words: &[u64]) -> u64 {
    let mut v = [
        k0 ^ 0x736f_6d65_7073_6575,
        k1 ^ 0x646f_7261_6e64_6f6d,
        k0 ^ 0x6c79_6765_6e65_7261,
        k1 ^ 0x7465_6462_7974_6573,
    ];
    let mut bytes = 0u64;
    for &m in words {
        v[3] ^= m;
        v = rounds(v, c);
        v[0] ^= m;
        bytes = bytes.wrapping_add(8);
    }
    // The last block: no bytes left over, and the length in bytes,
    // modulo 256, in the top byte.
    let last = (bytes & 0xff).rotate_right(8);
    v[3] ^= last;
    v = rounds(v, c);
    v[0] ^= last;
    v[2] ^= 0xff;
    v = rounds(v, d);
    v[0] ^ v[1] ^ v[2] ^ v[3]
}

#[cfg(test)]
#[allow(deprecated, clippy::unwrap_used)]
mod tests {
    use super::{sip, Keys};
    use core::hash::{Hasher, SipHasher};

    /// The compiler's own SipHash-2-4, for any key and message.
    fn reference(k0: u64, k1: u64, words: &[u64]) -> u64 {
        let mut h = SipHasher::new_with_keys(k0, k1);
        for w in words {
            h.write(&w.to_le_bytes());
        }
        h.finish()
    }

    #[test]
    fn the_hash_is_siphash() {
        // The published test vectors of SipHash-2-4: key 00..0f, the
        // empty message and the message 00..07.
        let (k0, k1) = (0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908);
        assert_eq!(sip(k0, k1, 2, 4, &[]), 0x726f_db47_dd0e_0e31);
        assert_eq!(
            sip(k0, k1, 2, 4, &[0x0706_0504_0302_0100]),
            0x93f5_f579_9a93_2462
        );
        // And against the compiler's implementation, for other keys and
        // lengths.
        let mut x = 0x1234_5678_9abc_def0u64;
        for _ in 0..200 {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let (a, b, c, d) = (x, x.rotate_left(17), !x, x ^ 0xffff);
            assert_eq!(sip(a, b, 2, 4, &[c]), reference(a, b, &[c]));
            assert_eq!(
                sip(a, b, 2, 4, &[c, d, a, b]),
                reference(a, b, &[c, d, a, b])
            );
            // The round counts are part of the function.
            assert_ne!(sip(a, b, 1, 3, &[c, d]), sip(a, b, 2, 4, &[c, d]));
        }
    }

    #[test]
    fn a_check_word_depends_on_key_and_every_word_and_is_never_zero() {
        let keys = Keys::new(1, 2);
        let base = keys.check([10, 20, 30]);
        assert_ne!(base, 0);
        assert_eq!(base & 1, 1);
        assert_eq!(base, keys.check([10, 20, 30]));
        for other in [[11, 20, 30], [10, 21, 30], [10, 20, 31], [20, 10, 30]] {
            assert_ne!(keys.check(other), base);
        }
        assert_ne!(Keys::new(1, 3).check([10, 20, 30]), base);
        assert_ne!(Keys::new(0, 2).check([10, 20, 30]), base);
        assert_ne!(keys.check([10, 20]), keys.check([10, 20, 0]));
    }
}
