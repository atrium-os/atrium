//! What every processor that runs can do, for a program that would use
//! more than the least of it (the note on vector registers, §3).
//!
//! These words are in the rate page, after the rate's
//! ([`crate::rate`]), under the same version. The kernel asks each
//! processor as it starts and keeps what **all** of them have, so
//! what a program reads there is true wherever it runs: a program
//! that asked its own processor would learn about the one it is on.
//! An instruction that needs registers the kernel has not turned on
//! is not named, whatever the processor says of itself.
//!
//! A program must do without: where there is no rate page, and
//! until the kernel has asked the processors, there is nothing to
//! read, and a word whose meaning this program does not know may
//! gain bits.

use crate::rate::{self, version_at, MOST_READS};

/// Where in the page the words begin.
pub const AT: usize = rate::WORDS;
/// How many there are.
pub const WORDS: usize = 3;

/// What the words say.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Processors {
    /// What all of them can do: the bits of [`crate::x86_64::Can`] or
    /// [`crate::aarch64::Can`].
    pub can: u64,
    /// The registers beside the general ones that the kernel turned
    /// on and keeps for each thread: on x86-64 as the extended
    /// control register has them, on arm64
    /// [`crate::aarch64::NEON`]. Never nought.
    pub registers: u64,
    /// How many bytes those registers take where a program saves
    /// them itself, in the form that does not depend on which of
    /// them were used (on x86-64 the standard form).
    pub saved: u64,
}

impl Processors {
    /// The words, the first first.
    #[must_use]
    pub const fn words(&self) -> [u64; WORDS] {
        [self.can, self.registers, self.saved]
    }

    /// What the page says, by whatever loads its word `n`: nothing
    /// if the kernel has not said it, or was writing the page at each
    /// of [`MOST_READS`] readings.
    pub fn read(mut load: impl FnMut(usize) -> u64) -> Option<Processors> {
        let [can, registers, saved] = [AT, AT + 1, AT + 2];
        for _ in 0..MOST_READS {
            let version = load(version_at());
            if version & 1 != 0 {
                continue;
            }
            let read = Processors {
                can: load(can),
                registers: load(registers),
                saved: load(saved),
            };
            if load(version_at()) == version {
                return (version != 0 && read.registers != 0).then_some(read);
            }
        }
        None
    }
}
