//! No more than so many of something in any second.

/// Up to `MOST` of them.
#[derive(Clone, Copy, Debug)]
pub struct Pace<const MOST: usize> {
    /// How much the clock counts in a second.
    second: u64,
    /// When each of the last ones was, the oldest first.
    last: [Option<u64>; MOST],
}

impl<const MOST: usize> Pace<MOST> {
    /// None yet, by a clock that counts so much in a second.
    #[must_use]
    pub const fn new(second: u64) -> Pace<MOST> {
        Pace {
            second,
            last: [None; MOST],
        }
    }

    /// When there may be the next one.
    #[must_use]
    pub fn next(&self) -> u64 {
        match self.last.first() {
            Some(Some(at)) => at.saturating_add(self.second),
            Some(None) => 0,
            None => u64::MAX,
        }
    }

    /// Whether there may be one now, which then counts.
    pub fn may(&mut self, now: u64) -> bool {
        let may = now >= self.next();
        if let Some(oldest) = self.last.first_mut().filter(|_| may) {
            *oldest = Some(now);
            self.last.rotate_left(1);
        }
        may
    }
}
