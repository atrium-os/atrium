//! The rate page: what a program needs to turn the count of the
//! processor's time counter into nanoseconds without a trap (kernel
//! design §8.1).
//!
//! One read-only page of words in the root task's address space,
//! which the root task hands on. A program reads the counter with
//! the processor's own instruction and computes
//! `((count + offset) * multiplier) >> shift`, the sum and the
//! product taken in 128 bits: [`Rate::nanoseconds`]. The first word is a version that
//! is odd while the kernel writes the page, so a reader reads the
//! version, then the words, then the version again, and starts over
//! unless both readings are the same even number: [`Rate::read`].
//!
//! The kernel writes the page at boot. It is to write it again only
//! when the counter itself has jumped (across a suspend), with an
//! offset that takes the jump up, so that the time a program
//! computes never goes back.
//!
//! A program must do without the page: there is none where the
//! kernel does not know how often the counter counts (the boot
//! information's `time_hz` is 0 then, and no object of the list is
//! [`crate::boot::What::Rate`]). Such a program has the counter and
//! no unit for it; deadlines of `Wait` are counts and work all the
//! same.

/// How many nanoseconds a second has.
pub const SECOND: u64 = 1_000_000_000;
/// How many words of the page say the rate. After them comes what the
/// processors can do ([`crate::processors`]); the others are zero.
pub const WORDS: usize = 5;
/// The largest shift a page has.
pub const MOST_SHIFT: u32 = 97;
/// How often a reader starts over before it gives up.
pub const MOST_READS: u32 = 8;

/// The words of the page, by place.
mod at {
    pub const VERSION: usize = 0;
    pub const MULTIPLIER: usize = 1;
    pub const SHIFT: usize = 2;
    pub const OFFSET: usize = 3;
    pub const HZ: usize = 4;
}

/// Where the version is, for the other words under it.
pub(crate) const fn version_at() -> usize {
    at::VERSION
}

/// What the page says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rate {
    /// How often the kernel has written the page, twice over: even.
    pub version: u64,
    /// What a count is multiplied by.
    pub multiplier: u64,
    /// How many bits the product is shifted right by.
    pub shift: u32,
    /// What is added to the counter's count first, the sum taken in
    /// 128 bits: nought until the counter has jumped, and then what
    /// it had counted before it began again.
    pub offset: u64,
    /// How often the counter counts in a second: never nought.
    pub hz: u64,
}

impl Rate {
    /// The page of a counter that counts `hz` times a second, or
    /// nothing if the kernel does not know how often it counts. The
    /// multiplier is the largest that fits a word, so the time
    /// computed is short of the true one by less than one part in
    /// 2^62, and by less than a nanosecond besides.
    #[must_use]
    pub fn of(hz: u64) -> Option<Rate> {
        if hz == 0 {
            return None;
        }
        let mut shift = MOST_SHIFT;
        loop {
            let scaled = u128::from(SECOND).checked_shl(shift)?;
            let multiplier = scaled.checked_div(u128::from(hz))?;
            if let Ok(multiplier) = u64::try_from(multiplier) {
                // A counter faster than a count a nanosecond for
                // every bit of the shift leaves nothing to multiply
                // by.
                return (multiplier != 0).then_some(Rate {
                    version: 2,
                    multiplier,
                    shift,
                    offset: 0,
                    hz,
                });
            }
            shift = shift.checked_sub(1)?;
        }
    }

    /// The words of the page, the first first.
    #[must_use]
    pub fn words(&self) -> [u64; WORDS] {
        let mut words = [0u64; WORDS];
        let put = [
            (at::VERSION, self.version),
            (at::MULTIPLIER, self.multiplier),
            (at::SHIFT, u64::from(self.shift)),
            (at::OFFSET, self.offset),
            (at::HZ, self.hz),
        ];
        for (place, word) in put {
            if let Some(to) = words.get_mut(place) {
                *to = word;
            }
        }
        words
    }

    /// What the page says, by whatever loads its word `n`: nothing
    /// if the kernel was writing it at each of [`MOST_READS`]
    /// readings, or if its words are none a kernel writes.
    ///
    /// Each load must keep every later one after it (`Acquire`): on a
    /// processor that reads ahead, the second reading of the version
    /// could else be older than the words before it.
    pub fn read(mut load: impl FnMut(usize) -> u64) -> Option<Rate> {
        for _ in 0..MOST_READS {
            let version = load(at::VERSION);
            if version & 1 != 0 {
                continue;
            }
            let rate = Rate {
                version,
                multiplier: load(at::MULTIPLIER),
                shift: u32::try_from(load(at::SHIFT)).ok()?,
                offset: load(at::OFFSET),
                hz: load(at::HZ),
            };
            if load(at::VERSION) != version {
                continue;
            }
            let good =
                version != 0 && rate.multiplier != 0 && rate.shift <= MOST_SHIFT && rate.hz != 0;
            return good.then_some(rate);
        }
        None
    }

    /// The kernel's count of time for a count of the counter: what a
    /// deadline is a count of (`Wait`'s timeout register). The
    /// counter's count and the offset, at the most where the sum
    /// would pass it, as the kernel has it.
    #[must_use]
    pub const fn time(&self, count: u64) -> u64 {
        count.saturating_add(self.offset)
    }

    /// The nanoseconds of a count of the counter. The low 64 bits:
    /// they last 584 years.
    #[must_use]
    pub fn nanoseconds(&self, count: u64) -> u64 {
        // The sum in 128 bits: a count near the counter's end and an
        // offset must not wrap to a small number, or time would go
        // back (review finding C-T-10, point 4). It has 65 bits at
        // most, so the product is made in two halves.
        let low = u128::from(count.wrapping_add(self.offset));
        let high = u128::from(count.checked_add(self.offset).is_none());
        let multiplier = u128::from(self.multiplier);
        let below = low.wrapping_mul(multiplier);
        // What stands above the low word of the product: under 2^65.
        let above = high
            .wrapping_mul(multiplier)
            .wrapping_add(below.checked_shr(64).unwrap_or(0));
        let mask = u128::from(u64::MAX);
        let shifted = match self.shift.checked_sub(64) {
            Some(more) => above.checked_shr(more).unwrap_or(0),
            None => {
                let kept = (below & mask).checked_shr(self.shift).unwrap_or(0);
                let up = 64u32.saturating_sub(self.shift);
                above.checked_shl(up).unwrap_or(0) | kept
            }
        };
        // The low 64 bits, which is all the mask leaves.
        u64::try_from(shifted & mask).unwrap_or(u64::MAX)
    }
}
