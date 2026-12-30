//! SHA-256 as FIPS 180-4 has it, fed a piece at a time, so that a
//! server can hash a large file in many short steps.
//!
//! What is hashed here is no secret: nothing is done to hide it from
//! a clock or from who reads this memory later.
#![cfg_attr(not(test), no_std)]

/// A digest's length in bytes.
pub const LENGTH: usize = 32;
/// The bytes one round of the function takes in.
const BLOCK: usize = 64;

/// The first 32 bits of the fractional parts of the square roots of
/// the first eight primes (§5.3.3).
const START: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// The first 32 bits of the fractional parts of the cube roots of the
/// first 64 primes (§4.2.2).
const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// A hash that is being worked out.
#[derive(Clone, Debug)]
pub struct Sha256 {
    state: [u32; 8],
    /// The start of a block that is not whole yet.
    rest: [u8; BLOCK],
    /// How many bytes were taken in. A file is far below 2^61 bytes,
    /// past which the function is not defined.
    taken: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Sha256::new()
    }
}

impl Sha256 {
    /// Of nothing yet.
    #[must_use]
    pub const fn new() -> Sha256 {
        Sha256 {
            state: START,
            rest: [0; BLOCK],
            taken: 0,
        }
    }

    /// The digest of `bytes`.
    #[must_use]
    pub fn of(bytes: &[u8]) -> [u8; LENGTH] {
        let mut hash = Sha256::new();
        hash.take(bytes);
        hash.done()
    }

    /// How many bytes of [`Self::rest`] are there.
    fn held(&self) -> usize {
        usize::try_from(self.taken % 64).unwrap_or(0)
    }

    /// Take the next bytes in.
    pub fn take(&mut self, mut bytes: &[u8]) {
        let held = self.held();
        self.taken = self
            .taken
            .wrapping_add(u64::try_from(bytes.len()).unwrap_or(0));
        if held != 0 {
            let room = BLOCK.saturating_sub(held);
            let (now, later) = bytes.split_at(room.min(bytes.len()));
            for (to, from) in self.rest.iter_mut().skip(held).zip(now) {
                *to = *from;
            }
            if now.len() < room {
                return;
            }
            block(&mut self.state, &self.rest);
            bytes = later;
        }
        let (blocks, end) = bytes.as_chunks::<BLOCK>();
        for whole in blocks {
            block(&mut self.state, whole);
        }
        for (to, from) in self.rest.iter_mut().zip(end) {
            *to = *from;
        }
    }

    /// The digest of all that was taken in (§5.1.1: a one bit, then
    /// noughts, then the length in bits, to a whole block).
    #[must_use]
    pub fn done(mut self) -> [u8; LENGTH] {
        let bits = self.taken.wrapping_mul(8);
        self.take(&[0x80]);
        while self.held() != 56 {
            self.take(&[0]);
        }
        self.take(&bits.to_be_bytes());
        let mut digest = [0u8; LENGTH];
        for (to, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *to = word.to_be_bytes();
        }
        digest
    }
}

/// One block (§6.2.2).
fn block(state: &mut [u32; 8], bytes: &[u8; BLOCK]) {
    // The schedule's last sixteen words, the oldest first: each round
    // takes the first out and puts a new one behind the last.
    let mut w = [0u32; 16];
    for (to, from) in w.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *to = u32::from_be_bytes(*from);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for k in K {
        let [w0, w1, w2, w3, w4, w5, w6, w7, w8, w9, w10, w11, w12, w13, w14, w15] = w;
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add((e & f) ^ (!e & g))
            .wrapping_add(k)
            .wrapping_add(w0);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
        (h, g, f, e) = (g, f, e, d.wrapping_add(t1));
        (d, c, b, a) = (c, b, a, t1.wrapping_add(t2));
        let low = w1.rotate_right(7) ^ w1.rotate_right(18) ^ (w1 >> 3);
        let high = w14.rotate_right(17) ^ w14.rotate_right(19) ^ (w14 >> 10);
        let next = w0.wrapping_add(low).wrapping_add(w9).wrapping_add(high);
        w = [
            w1, w2, w3, w4, w5, w6, w7, w8, w9, w10, w11, w12, w13, w14, w15, next,
        ];
    }
    for (word, new) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *word = word.wrapping_add(new);
    }
}

#[cfg(test)]
mod tests;
