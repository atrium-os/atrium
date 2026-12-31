//! Memory by physical address, in words (design decision C-D3).

use crate::kernel::Owned;
use crate::layout::MAX_PHYS_BITS;
use crate::pte::{Architecture, X86_64};

/// `index`, if it is below `size`; and where the processor only
/// guesses that it is, nought.
///
/// A processor goes on past a comparison before it knows how that ends.
/// An index out of a program's registers that is beyond its table would
/// then be read with all the same, and what is found there, which may
/// be anything of the direct map, leaves its trace in the caches
/// (review finding C-SP-1). So the index is also cut by arithmetic,
/// which nothing guesses at: all its bits stay if neither it nor
/// `size - 1 - index` has its top bit set, and none otherwise. For a
/// size of up to 2^63 that is so for every index below it and for no
/// other. Every place in a table that a program can choose is made
/// here.
#[inline]
pub(crate) fn within(index: u64, size: u64) -> Option<u64> {
    if index >= size {
        return None;
    }
    // The compiler knows the comparison's outcome here and would leave
    // the cut out; it does not know this copy of the size.
    Some(index & cut(index, core::hint::black_box(size)))
}

/// Every bit if `index` is below `size`, which is 1 to 2^63, and no
/// bit if it is not.
#[inline]
const fn cut(index: u64, size: u64) -> u64 {
    let beyond = index | size.wrapping_sub(1).wrapping_sub(index);
    (beyond >> 63).wrapping_sub(1)
}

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
    #[inline]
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
    #[inline]
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// The address `words` words further on.
    #[inline]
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
    #[inline]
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

/// A point at which the order matters in which others see what the
/// kernel wrote: the walkers of the other processors read the tables
/// and take no lock, and a processor may keep a translation, or
/// instructions, that it read before. x86-64 shows stores in their
/// order and keeps its instruction caches right by itself; arm64 does
/// neither. All of it is done as the call returns, on every
/// processor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Order {
    /// Entries come next, to memory that was written before: a table
    /// or a frame that was zeroed. Nobody may see the entry and not
    /// yet the noughts.
    BeforeEntries,
    /// `count` entries from the one at `at` on were written where
    /// there was nothing: whoever is told of them finds them.
    Stored {
        /// The first.
        at: Phys,
        /// How many.
        count: u64,
    },
    /// `count` entries from the one at `at` on were made nought. No
    /// processor has a translation by them any more when this
    /// returns, so that the place can be written again: arm64 may put
    /// an old and a new one together ("break before make"). It does
    /// not take the place of the answers of the cores, which say
    /// that nobody *uses* what was there.
    Cleared {
        /// The first.
        at: Phys,
        /// How many.
        count: u64,
        /// The address they translated and how many of its bits lie
        /// beneath all of them, if that is known; else any address
        /// may have been meant: a table was cut loose, with all that
        /// was reached through it.
        range: Option<(u64, u8)>,
        /// Whose translations they were.
        whose: Whose,
    },
    /// Who reads without the lock sees what was stored before this
    /// if it sees what is stored after it: the page the kernel
    /// publishes, whose version says whether its words go together.
    InTurn,
    /// The `bytes` from `at` on are about to be mapped to be run.
    /// Instructions a processor read there earlier are gone when
    /// this returns.
    Code {
        /// The first.
        at: Phys,
        /// How many.
        bytes: u64,
    },
}

/// Whose translations went through entries that were made nought
/// ([`Order::Cleared`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Whose {
    /// A program's address space, with this number
    /// ([`Header::space_number`](crate::Header::space_number); 0 is
    /// shared).
    Space(u8),
    /// A device's: no processor translates by them. The IOMMU is told
    /// with the record of the call and answers in its own time, so
    /// here it may still have them.
    Device,
    /// Nobody's any more: no table led here when they were cleared,
    /// so no processor can find the place again. What was read
    /// through it before is forgotten as told when it was cut loose,
    /// or with the whole address space by each core's answer; and
    /// nothing is mapped here before the table is installed anew.
    Nobody,
}

/// The memory the kernel manages.
///
/// In the kernel this is the direct map; on the host an array. `&mut`
/// access is the kernel lock: whoever holds the one `&mut` holds the
/// lock (kernel spec §5.5).
pub trait Mem {
    /// The processor whose translation tables lie in this memory.
    type Arch: Architecture;

    /// What a processor that keeps no order of its own has to be told
    /// here ([`Order`]). On x86-64 there is nothing to do.
    fn order(&mut self, what: Order);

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
    type Arch = X86_64;

    fn order(&mut self, _: Order) {}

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

/// Memory with the kernel's own ranges fenced off: every access to a
/// word of a range that [`crate::Boot`] lists as owned is refused as
/// if there were no memory there. Nothing in this crate reads or
/// writes those ranges, so a refusal is a fault of the kernel's and
/// stops it before the word is touched (review finding C-H0-1).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Fenced<'a, M> {
    inner: M,
    owned: &'a [Owned],
}

impl<'a, M: Mem> Fenced<'a, M> {
    /// `inner`, without the ranges of `owned`.
    #[must_use]
    pub const fn new(inner: M, owned: &'a [Owned]) -> Self {
        Fenced { inner, owned }
    }

    /// The memory beneath, for the hardware layer's own use of its
    /// ranges.
    #[must_use]
    pub const fn inner(&self) -> &M {
        &self.inner
    }

    /// Whether `words` words from `from` on are clear of every owned
    /// range. A range whose end cannot be computed is clear of
    /// nothing.
    fn clear(&self, from: Phys, words: u64) -> Result<(), Fault> {
        let end = words
            .checked_mul(8)
            .and_then(|bytes| from.raw().checked_add(bytes))
            .ok_or(Fault::NoMemory(from))?;
        for o in self.owned {
            let owned_end = o
                .base
                .raw()
                .checked_add(o.bytes)
                .ok_or(Fault::NoMemory(from))?;
            if end > o.base.raw() && owned_end > from.raw() {
                return Err(Fault::NoMemory(from));
            }
        }
        Ok(())
    }
}

impl<M: Mem> Mem for Fenced<'_, M> {
    type Arch = M::Arch;

    fn order(&mut self, what: Order) {
        self.inner.order(what);
    }

    fn load(&self, at: Phys) -> Result<u64, Fault> {
        self.clear(at, 1)?;
        self.inner.load(at)
    }

    fn store(&mut self, at: Phys, word: u64) -> Result<(), Fault> {
        self.clear(at, 1)?;
        self.inner.store(at, word)
    }

    fn zero(&mut self, from: Phys, words: u64) -> Result<(), Fault> {
        self.clear(from, words)?;
        self.inner.zero(from, words)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{cut, within, ArrayMem, Fault, Fenced, Mem, Owned, Phys};

    /// An index below the size is itself, any other is none: the cut
    /// that is there for the processor's guesses takes nothing from
    /// an index that is good.
    #[test]
    fn an_index_is_whole_inside_its_table_and_none_outside() {
        for size in [0, 1, 2, 3, 64, 512, 1 << 14, 1 << 32, 1 << 63] {
            for index in [
                0,
                1,
                2,
                63,
                64,
                511,
                512,
                (1 << 14) - 1,
                1 << 14,
                u64::MAX >> 1,
                1 << 63,
                (1 << 63) + 1,
                (1 << 63) + 64,
                (1 << 63) + (1 << 14),
                u64::MAX,
            ] {
                assert_eq!(within(index, size), (index < size).then_some(index));
                // What a guess past the comparison is left with.
                if size != 0 {
                    let all = if index < size { u64::MAX } else { 0 };
                    assert_eq!(cut(index, size), all, "{index} of {size}");
                }
            }
        }
    }

    /// The kernel's own ranges are not memory to the kernel proper:
    /// reading, writing and zeroing are refused for every word of
    /// them, for a zeroing that only touches one, and nothing is
    /// written by a refused call.
    #[test]
    fn fenced_memory_refuses_every_word_of_an_owned_range() {
        let base = Phys::new(0x4000).unwrap();
        let at = |i: u64| base.word(i).unwrap();
        let owned = [
            Owned {
                base: at(2),
                bytes: 16,
            },
            Owned {
                base: at(6),
                bytes: 8,
            },
        ];
        let mut m = Fenced::new(ArrayMem::<8>::new(base, 0xdead), &owned);
        for i in 0..8 {
            let fenced = matches!(i, 2 | 3 | 6);
            let refused = Err(Fault::NoMemory(at(i)));
            assert_eq!(m.load(at(i)), if fenced { refused } else { Ok(0xdead) });
            assert_eq!(m.store(at(i), i).is_ok(), !fenced);
        }
        for (from, words, ok) in [
            (0, 2, true),
            (0, 3, false),
            (1, 4, false),
            (3, 1, false),
            (4, 2, true),
            (4, 3, false),
            (7, 1, true),
        ] {
            let before = m.clone();
            let r = m.zero(at(from), words);
            assert_eq!(r.is_ok(), ok, "{from} {words}");
            if !ok {
                assert_eq!(m, before);
            }
        }
        for i in [2, 3, 6] {
            assert_eq!(m.inner().load(at(i)), Ok(0xdead));
        }
        // A range that ends beyond what a number holds is clear of
        // nothing.
        assert!(m.zero(at(7), u64::MAX).is_err());
    }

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
