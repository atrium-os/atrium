//! Shares by app (docs/spec/columen-scheduler.md §25): on each core an
//! asker has one share of a turn, and its threads that are ready at the
//! same time divide it. How many those are is taken from the turns they
//! had. Nothing here calls the kernel.

/// One thread that is ready all the time: numbers are in 256ths of it.
pub const ONE: u32 = 256;

/// An asker on a core.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Share {
    /// Whose; nobody's is nought.
    badge: u64,
    core: u32,
    /// How many times it has there, given out or not all taken back.
    times: u32,
    /// How many of them are ready together, as far as is known.
    number: u32,
    /// The turns they had since the last look, in 256ths, also those
    /// of times that ended since, and the most that one of them had.
    turns: u64,
    most: u64,
    /// Without a time it is remembered until then: else one that ends
    /// its times and asks again would begin at one each time.
    until: u64,
}

impl Share {
    /// Nobody's.
    pub const EMPTY: Share = Share {
        badge: 0,
        core: 0,
        times: 0,
        number: ONE,
        turns: 0,
        most: 0,
        until: 0,
    };
}

/// The turns that a use of `ran` was with slices of `slice`, in 256ths.
#[must_use]
pub fn turns(ran: u64, slice: u64) -> u64 {
    let ran = u128::from(ran).saturating_mul(u128::from(ONE));
    let turns = ran.checked_div(u128::from(slice)).unwrap_or(ran);
    u64::try_from(turns).unwrap_or(u64::MAX)
}

/// The slice of a thread that asked for `asked`, one of `number` that
/// are ready together: none is under `least`, or over what was asked.
#[must_use]
pub fn slice(asked: u64, number: u32, least: u64) -> u64 {
    let whole = u128::from(asked).saturating_mul(u128::from(ONE));
    let part = whole.checked_div(u128::from(number.max(ONE)));
    let part = part.and_then(|part| u64::try_from(part).ok());
    part.unwrap_or(asked).max(least).min(asked)
}

/// How many are ready together after a look in which an asker's threads
/// had `turns`, and the thread of the core that was ready the longest
/// `most`. It goes up at once and comes back by halves; and what was
/// not ready all the time says nothing of how many wake with it.
#[must_use]
pub fn number(was: u32, turns: u64, most: u64) -> u32 {
    let together = u128::from(turns).saturating_mul(u128::from(ONE));
    let Some(now) = together.checked_div(u128::from(most)) else {
        return was;
    };
    if turns.saturating_mul(10) < most.saturating_mul(9) {
        return was;
    }
    let now = u32::try_from(now).unwrap_or(u32::MAX).max(ONE);
    if now >= was {
        now
    } else {
        was.saturating_sub(was.saturating_sub(now).div_ceil(2))
    }
}

/// The askers that have a time that shares on some core, or had one
/// lately. There are as many rows as there can be times, so whoever has
/// one has a row.
pub(crate) struct Shares<'a> {
    rows: &'a mut [Share],
    /// How long one without a time is remembered.
    keep: u64,
}

impl<'a> Shares<'a> {
    pub(crate) fn over(rows: &'a mut [Share], keep: u64) -> Shares<'a> {
        Shares { rows, keep }
    }

    fn find(&mut self, badge: u64, core: u32) -> Option<&mut Share> {
        self.rows
            .iter_mut()
            .find(|row| badge != 0 && (row.badge, row.core) == (badge, core))
    }

    /// Another time of this asker's on `core`: how many are ready
    /// together there as far as is known. None if the table is full,
    /// which it cannot be with a row for each time.
    pub(crate) fn given(&mut self, badge: u64, core: u32) -> Option<u32> {
        if let Some(row) = self.find(badge, core) {
            row.times = row.times.saturating_add(1);
            return Some(row.number);
        }
        // Nobody's comes before one that is remembered, and of those
        // the one that will be forgotten first.
        let row = self
            .rows
            .iter_mut()
            .filter(|row| row.times == 0)
            .min_by_key(|row| (row.badge != 0, row.until))?;
        *row = Share {
            badge,
            core,
            times: 1,
            ..Share::EMPTY
        };
        Some(row.number)
    }

    /// One of them is nobody's again.
    pub(crate) fn gone(&mut self, badge: u64, core: u32, now: u64) {
        let until = now.saturating_add(self.keep);
        if let Some(row) = self.find(badge, core) {
            row.times = row.times.saturating_sub(1);
            row.until = until;
        }
    }

    pub(crate) fn number(&self, badge: u64, core: u32) -> u32 {
        let is = |row: &&Share| (row.badge, row.core) == (badge, core);
        self.rows.iter().find(is).map_or(ONE, |row| row.number)
    }

    /// A thread of this asker's had `more` turns, and with them `all`
    /// since the last look.
    pub(crate) fn had(&mut self, badge: u64, core: u32, more: u64, all: u64) {
        if let Some(row) = self.find(badge, core) {
            row.turns = row.turns.saturating_add(more);
            row.most = row.most.max(all);
        }
    }

    /// The end of a look at `core`: the numbers anew. Whether anybody
    /// had a turn there.
    pub(crate) fn close(&mut self, core: u32, now: u64) -> bool {
        for row in self.rows.iter_mut() {
            if row.badge != 0 && row.times == 0 && row.until <= now {
                *row = Share::EMPTY;
            }
        }
        let here = |row: &&mut Share| row.badge != 0 && row.core == core;
        let (mut most, mut askers) = (0u64, 0u32);
        for row in self.rows.iter_mut().filter(here) {
            most = most.max(row.most);
            askers = askers.saturating_add(u32::from(row.times != 0));
        }
        for row in self.rows.iter_mut().filter(here) {
            // Alone it has nobody to be fair to.
            row.number = if askers < 2 && row.times != 0 {
                ONE
            } else {
                number(row.number, row.turns, most)
            };
            (row.turns, row.most) = (0, 0);
        }
        most != 0
    }

    /// Whether there is anything to look at on `core`: two askers, one
    /// of them with two times, or a time that is shorter than asked.
    pub(crate) fn needs(&self, core: u32) -> bool {
        let here = |row: &&Share| row.times != 0 && row.core == core;
        let rows = || self.rows.iter().filter(here);
        rows().any(|row| row.number > ONE) || (rows().count() >= 2 && rows().any(|r| r.times >= 2))
    }

    #[cfg(test)]
    pub(crate) fn times(&self, badge: u64, core: u32) -> u32 {
        let is = |row: &&Share| (row.badge, row.core) == (badge, core);
        self.rows.iter().find(is).map_or(0, |row| row.times)
    }
}
