//! Where a connection's bytes are in the memory that an app shares with its
//! stack. Only what this names is ever read or written.

use crate::gaps::Piece;

/// The shortest and the longest ring, as powers of two.
pub const LEAST: u8 = 12;
/// See [`LEAST`].
pub const MOST: u8 = 22;

/// One ring.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ring {
    /// Where it begins in that memory.
    at: usize,
    /// How many bytes it has, as a power of two.
    bits: u8,
}

/// Some bytes of that memory: from where, and how many.
pub type Run = (usize, usize);

impl Ring {
    /// At this place of a memory of `all` bytes. Nothing if it would reach out
    /// of it, if it begins within a page, or has a length that is none.
    #[must_use]
    pub fn new(at: usize, bits: u8, all: usize) -> Option<Ring> {
        if !(LEAST..=MOST).contains(&bits) || at & 0xfff != 0 {
            return None;
        }
        let end = at.checked_add(1usize.checked_shl(bits.into())?)?;
        (end <= all).then_some(Ring { at, bits })
    }

    /// How many bytes it has.
    #[must_use]
    pub fn length(&self) -> u32 {
        1u32.checked_shl(self.bits.into()).unwrap_or(0)
    }

    /// Whether both have a place in common.
    #[must_use]
    pub fn meets(&self, other: &Ring) -> bool {
        self.at < other.end() && other.at < self.end()
    }

    fn end(&self) -> usize {
        let length = 1usize.checked_shl(self.bits.into()).unwrap_or(0);
        self.at.saturating_add(length)
    }

    /// Where these bytes are, as the app counts them: in one run, or in two if
    /// the ring's end is between them. Nothing if they are more than it has.
    #[must_use]
    pub fn runs(&self, (from, end): Piece) -> Option<[Run; 2]> {
        let length = 1usize.checked_shl(self.bits.into())?;
        let many = usize::try_from(end.checked_sub(from)?).ok()?;
        if many > length {
            return None;
        }
        let low = length.checked_sub(1)?;
        let first = usize::try_from(from & u64::try_from(low).ok()?).ok()?;
        let until = length.checked_sub(first)?.min(many);
        Some([
            (self.at.checked_add(first)?, until),
            (self.at, many.checked_sub(until)?),
        ])
    }
}
