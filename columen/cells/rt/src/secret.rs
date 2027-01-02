//! Numbers that only who has a secret can know beforehand: SipHash-2-4
//! (Aumasson and Bernstein, 2012), over words of 64 bits.

use crate::record::{Given, Record};

/// A secret of this start of the machine. It says nothing of itself.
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
    /// What a cell was given ([`Given::Secret`]), if it was given one.
    #[must_use]
    pub fn of_record(record: &Record<'_>) -> Option<Secret> {
        let mut halves = record.all(Given::Secret).map(|(_, half)| half);
        Some(Secret([halves.next()?, halves.next()?]))
    }

    /// Another secret, for the one with this number. Who has it learns
    /// nothing of this one, nor of any other's.
    #[must_use]
    pub fn for_one(&self, number: u64) -> Secret {
        Secret([self.of(&[number, 0]), self.of(&[number, 1])])
    }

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

#[cfg(test)]
mod tests {
    use super::Secret;
    use crate::record::{write, Given, Places, Record};

    /// The first and the ninth of the values that its authors give.
    #[test]
    fn the_hash_is_siphash() {
        let key = Secret([0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908]);
        assert_eq!(key.of(&[]), 0x726f_db47_dd0e_0e31);
        assert_eq!(key.of(&[0x0706_0504_0302_0100]), 0x93f5_f579_9a93_2462);
    }

    #[test]
    fn a_cell_is_given_both_halves() {
        let places = Places {
            trap_page: 0x4000,
            buffer: 0x6000,
            stack: 0x8000,
            stack_end: 0xc000,
        };
        let of = |given: &[(Given, u32, u64)]| {
            let bytes = write(&places, given)?;
            let mut words = [0u64; 128];
            for (to, from) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
                *to = u64::from_le_bytes(*from);
            }
            Secret::of_record(&Record::read(&words)?).map(|secret| secret.0)
        };
        let (one, two) = ((Given::Secret, 5, 7), (Given::Secret, 6, 8));
        assert_eq!(of(&[one, two]), Some([7, 8]));
        assert_eq!(of(&[one]), None);
        let all = Secret([1, 2]);
        let [a, b] = [3, 4].map(|n| all.for_one(n).0);
        assert!(a != b && a[0] != a[1] && a == all.for_one(3).0);
    }
}
