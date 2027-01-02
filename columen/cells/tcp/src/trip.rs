//! How long a round trip takes, and how long to wait for an answer: RFC 6298,
//! with FreeBSD's bounds. All times are in microseconds.

/// The long timer before anything was measured, and its least and most.
const FIRST: u64 = 1_000_000;
/// See [`FIRST`].
const LEAST: u64 = 200_000;
/// See [`FIRST`].
const MOST: u64 = 64_000_000;
/// The least spread that is counted with: a clock's step elsewhere.
const STEP: u64 = 1_000;

/// What is known of the round trip.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Trip {
    /// Its mean and its spread, if it was measured.
    mean: Option<(u64, u64)>,
    /// The shortest that there was.
    shortest: u64,
}

impl Trip {
    /// It took so long this time.
    pub fn took(&mut self, time: u64) {
        let time = time.clamp(1, MOST);
        self.mean = Some(match self.mean {
            None => (time, time >> 1),
            Some((mean, spread)) => {
                let off = mean.abs_diff(time);
                let spread = spread.saturating_sub(spread >> 2).saturating_add(off >> 2);
                let mean = mean.saturating_sub(mean >> 3).saturating_add(time >> 3);
                (mean.max(1), spread)
            }
        });
        if self.shortest == 0 || time < self.shortest {
            self.shortest = time;
        }
    }

    /// Its mean, or nought.
    #[must_use]
    pub fn mean(&self) -> u64 {
        self.mean.map_or(0, |(mean, _)| mean)
    }

    /// The shortest, or nought.
    #[must_use]
    pub const fn shortest(&self) -> u64 {
        self.shortest
    }

    /// How long to wait for an answer before everything counts as lost, after
    /// it was so `tries` times already.
    #[must_use]
    pub fn long(&self, tries: u32) -> u64 {
        let once = match self.mean {
            None => FIRST,
            Some((mean, spread)) => {
                let spread = spread.saturating_mul(4).max(STEP);
                mean.saturating_add(spread).max(LEAST)
            }
        };
        let doubled = 1u64.checked_shl(tries).unwrap_or(u64::MAX);
        once.saturating_mul(doubled).min(MOST)
    }

    /// How long after the last packet the probe goes: RFC 8985, 7.2. `alone`
    /// is a packet that the other end may answer late, as it waits for
    /// another.
    #[must_use]
    pub fn probe(&self, alone: bool) -> u64 {
        /// The latest that an answer is held back for.
        const HELD: u64 = 200_000;
        let Some((mean, _)) = self.mean else {
            return FIRST;
        };
        let held = if alone { HELD } else { 2_000 };
        let wait = mean.saturating_mul(2).saturating_add(held);
        wait.min(self.long(0))
    }
}
