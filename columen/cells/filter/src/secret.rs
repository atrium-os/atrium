//! Numbers that only who has a secret can know beforehand: SipHash-2-4
//! (Aumasson and Bernstein, 2012), over words of 64 bits.

/// A secret of this start of the machine.
#[derive(Clone, Copy)]
pub struct Secret(pub [u64; 2]);

/// The four words that are stirred.
struct State([u64; 4]);

impl State {
    fn round(&mut self) {
        let [a, b, c, d] = &mut self.0;
        *a = a.wrapping_add(*b);
        *b = b.rotate_left(13) ^ *a;
        *a = a.rotate_left(32);
        *c = c.wrapping_add(*d);
        *d = d.rotate_left(16) ^ *c;
        *a = a.wrapping_add(*d);
        *d = d.rotate_left(21) ^ *a;
        *c = c.wrapping_add(*b);
        *b = b.rotate_left(17) ^ *c;
        *c = c.rotate_left(32);
    }

    fn take(&mut self, word: u64) {
        let [.., d] = &mut self.0;
        *d ^= word;
        self.round();
        self.round();
        let [a, ..] = &mut self.0;
        *a ^= word;
    }
}

impl Secret {
    /// The number that belongs to these words, which are fewer than 32.
    #[must_use]
    pub fn of(&self, words: &[u64]) -> u64 {
        let [k, l] = self.0;
        let mut state = State([
            k ^ 0x736f_6d65_7073_6575,
            l ^ 0x646f_7261_6e64_6f6d,
            k ^ 0x6c79_6765_6e65_7261,
            l ^ 0x7465_6462_7974_6573,
        ]);
        for word in words {
            state.take(*word);
        }
        // The last one has the count of bytes at its top.
        let count = u64::try_from(words.len()).unwrap_or(0);
        state.take(count.wrapping_mul(8) << 56);
        let [_, _, c, _] = &mut state.0;
        *c ^= 0xff;
        for _ in 0..4 {
            state.round();
        }
        let [a, b, c, d] = state.0;
        a ^ b ^ c ^ d
    }
}
