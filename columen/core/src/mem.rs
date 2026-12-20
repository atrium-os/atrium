//! Memory by physical address, in words (design decision C-D3).

use crate::layout::MAX_PHYS_BITS;

/// The address of an aligned 64-bit word of physical memory.
///
/// Having one says nothing about what is there: it is a number that
/// passed the checks an address must pass (aligned, within the range a
/// processor can address). Meaning comes from the handles of
/// `handle.rs`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Phys(u64);

impl Phys {
    /// An address, or `None` if it is not a multiple of 8 or lies beyond
    /// what a processor can address.
    #[must_use]
    pub const fn new(raw: u64) -> Option<Phys> {
        let limit = match 1u64.checked_shl(MAX_PHYS_BITS) {
            Some(limit) => limit,
            None => return None,
        };
        if raw & 7 == 0 && raw < limit {
            Some(Phys(raw))
        } else {
            None
        }
    }

    /// The number.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// The address `words` words further on.
    #[must_use]
    pub const fn word(self, words: u64) -> Option<Phys> {
        match words.checked_mul(8) {
            Some(bytes) => match self.0.checked_add(bytes) {
                Some(raw) => Phys::new(raw),
                None => None,
            },
            None => None,
        }
    }

    /// Whether the address is a multiple of `2^bits`.
    #[must_use]
    pub const fn aligned(self, bits: u32) -> bool {
        match 1u64.checked_shl(bits) {
            Some(size) => self.0 & size.wrapping_sub(1) == 0,
            None => false,
        }
    }
}

/// Why the kernel could not go on. None of these is an answer to a
/// user: each means the kernel's own memory is not what the kernel
/// wrote, and the only safe continuation is to stop.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Fault {
    /// The address is not memory the kernel was given at boot.
    NoMemory(Phys),
    /// A number that should be an address is not one (not aligned, or
    /// out of range).
    BadAddress(u64),
    /// What is at the address is not what the link that led there says:
    /// the self-check word does not match (design review, question 4).
    NotAnObject(Phys),
    /// A field holds a value no code path writes.
    Corrupt(Phys),
}

/// The memory the kernel manages.
///
/// In the kernel this is the direct map; on the host an array. `&mut`
/// access is the kernel lock: whoever holds the one `&mut` holds the
/// lock (kernel spec §5.5).
pub trait Mem {
    /// Read one word.
    ///
    /// # Errors
    /// `NoMemory` if the address is not memory given at boot.
    fn load(&self, at: Phys) -> Result<u64, Fault>;

    /// Write one word.
    ///
    /// # Errors
    /// `NoMemory` as for `load`.
    fn store(&mut self, at: Phys, word: u64) -> Result<(), Fault>;

    /// Write `words` zero words from `from` on. Either all of the range
    /// is memory and is zeroed, or nothing is written.
    ///
    /// # Errors
    /// `NoMemory` if any word of the range is not memory given at boot.
    fn zero(&mut self, from: Phys, words: u64) -> Result<(), Fault>;
}

/// Memory for tests and the lockstep run: `WORDS` words that begin at a
/// base address. No allocation, so it is usable from this crate's own
/// tests.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ArrayMem<const WORDS: usize> {
    base: Phys,
    words: [u64; WORDS],
}

impl<const WORDS: usize> ArrayMem<WORDS> {
    /// Memory beginning at `base`, filled with `fill` so that a test can
    /// tell zeroed memory from memory nobody wrote.
    #[must_use]
    pub const fn new(base: Phys, fill: u64) -> Self {
        ArrayMem {
            base,
            words: [fill; WORDS],
        }
    }

    /// The first address.
    #[must_use]
    pub const fn base(&self) -> Phys {
        self.base
    }

    /// The address after the last word, if it is one.
    #[must_use]
    pub fn end(&self) -> Option<Phys> {
        self.base.word(u64::try_from(WORDS).ok()?)
    }

    fn index(&self, at: Phys) -> Result<usize, Fault> {
        at.raw()
            .checked_sub(self.base.raw())
            .and_then(|bytes| bytes.checked_div(8))
            .and_then(|i| usize::try_from(i).ok())
            .filter(|i| *i < WORDS)
            .ok_or(Fault::NoMemory(at))
    }
}

impl<const WORDS: usize> Mem for ArrayMem<WORDS> {
    fn load(&self, at: Phys) -> Result<u64, Fault> {
        let i = self.index(at)?;
        self.words.get(i).copied().ok_or(Fault::NoMemory(at))
    }

    fn store(&mut self, at: Phys, word: u64) -> Result<(), Fault> {
        let i = self.index(at)?;
        *self.words.get_mut(i).ok_or(Fault::NoMemory(at))? = word;
        Ok(())
    }

    fn zero(&mut self, from: Phys, words: u64) -> Result<(), Fault> {
        let first = self.index(from)?;
        let count = usize::try_from(words).map_err(|_| Fault::NoMemory(from))?;
        let end = first.checked_add(count).ok_or(Fault::NoMemory(from))?;
        self.words
            .get_mut(first..end)
            .ok_or(Fault::NoMemory(from))?
            .fill(0);
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{ArrayMem, Fault, Mem, Phys};

    #[test]
    fn an_address_is_aligned_and_in_range() {
        assert!(Phys::new(0x1000).is_some());
        assert_eq!(Phys::new(0x1004), None);
        assert_eq!(Phys::new(1 << 52), None);
        assert_eq!(Phys::new(u64::MAX - 7), None);
        let a = Phys::new(0x1000).unwrap();
        assert_eq!(a.word(3).map(Phys::raw), Some(0x1018));
        assert_eq!(a.word(u64::MAX), None);
        assert!(a.aligned(12) && !a.aligned(13) && !a.aligned(64));
    }

    #[test]
    fn array_memory_has_exactly_its_words() {
        let base = Phys::new(0x4000).unwrap();
        let mut m = ArrayMem::<8>::new(base, 0xdead);
        let last = base.word(7).unwrap();
        let past = base.word(8).unwrap();
        let before = Phys::new(0x3ff8).unwrap();
        assert_eq!(m.end(), Some(past));
        assert_eq!(m.load(last), Ok(0xdead));
        assert_eq!(m.load(past), Err(Fault::NoMemory(past)));
        assert_eq!(m.load(before), Err(Fault::NoMemory(before)));
        assert_eq!(m.store(past, 1), Err(Fault::NoMemory(past)));
        m.store(last, 7).unwrap();
        assert_eq!(m.load(last), Ok(7));
        // Zeroing is all or nothing.
        let untouched = m.clone();
        assert_eq!(
            m.zero(base.word(6).unwrap(), 3),
            Err(Fault::NoMemory(base.word(6).unwrap()))
        );
        assert_eq!(m, untouched);
        m.zero(base.word(6).unwrap(), 2).unwrap();
        assert_eq!(
            (m.load(base.word(5).unwrap()), m.load(last)),
            (Ok(0xdead), Ok(0))
        );
    }
}
