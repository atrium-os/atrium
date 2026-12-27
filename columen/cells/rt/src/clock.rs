//! Time for a cell (kernel spec §8.1): the rate page and the
//! processor's time counter.
//!
//! The kernel may write the rate page at any moment (the counter
//! jumped across a suspend), so it is read as atomics, by the ABI's
//! own reader (`columen_abi::rate::Rate::read`), which takes the
//! version before and after and starts over on a difference.

use columen_abi::rate::Rate;
use core::sync::atomic::{AtomicU64, Ordering};

/// The words of the rate page that a reader looks at.
pub const WORDS: usize = columen_abi::rate::WORDS;

/// The rate page of a cell.
#[derive(Clone, Copy)]
pub struct Clock<'a> {
    page: &'a [AtomicU64; WORDS],
}

impl<'a> Clock<'a> {
    /// The clock over the words of the rate page.
    #[must_use]
    pub const fn over(page: &'a [AtomicU64; WORDS]) -> Clock<'a> {
        Clock { page }
    }

    /// What the page says now, or nothing if the kernel was writing
    /// it at every reading or it is no rate page.
    #[must_use]
    pub fn rate(&self) -> Option<Rate> {
        Rate::read(|n| self.page.get(n).map_or(0, |w| w.load(Ordering::Acquire)))
    }

    /// The deadline that is `nanoseconds` after the count `now` of
    /// the time counter: what a blocking trap's deadline register
    /// takes. Never [`columen_abi::NO_WAIT`] and never
    /// [`columen_abi::FOREVER`]: a deadline that would be either is
    /// the nearest count that is a deadline. Nothing without a rate.
    #[must_use]
    pub fn after(&self, now: u64, nanoseconds: u64) -> Option<u64> {
        let rate = self.rate()?;
        let counts = u128::from(nanoseconds)
            .checked_mul(u128::from(rate.hz))?
            .div_ceil(u128::from(columen_abi::rate::SECOND));
        let counts = u64::try_from(counts).unwrap_or(u64::MAX);
        let at = rate.time(now).saturating_add(counts);
        Some(at.clamp(
            columen_abi::NO_WAIT.saturating_add(1),
            columen_abi::FOREVER.saturating_sub(1),
        ))
    }
}
