//! Which of this cell's lines is to be said next, and when. The log may be
//! slow, and everybody waits while this cell waits for it: so there is one
//! at a time, with a pause after each, and one that did not arrive is said
//! again.

/// How much of a second there is at least between two lines: a quarter.
const PAUSE: u64 = 4;

#[derive(Clone, Copy, Debug)]
struct Row {
    /// The number as it was looked at last.
    seen: u64,
    /// When it is looked at again.
    next: u64,
    /// It is to be said since then.
    owed: Option<u64>,
}

/// `N` lines with a number each, which grows.
#[derive(Clone, Debug)]
pub struct Lines<const N: usize> {
    rows: [Row; N],
    /// When the next one may be said.
    next: u64,
    second: u64,
}

impl<const N: usize> Lines<N> {
    /// None was said yet, by a clock that counts so much in a second.
    #[must_use]
    pub const fn new(second: u64) -> Lines<N> {
        let row = Row {
            seen: 0,
            next: 0,
            owed: None,
        };
        Lines {
            rows: [row; N],
            next: 0,
            second,
        }
    }

    /// The `n`th number is this by now. It is worth a line if it grew by more
    /// than `least` since it was looked at, which is every so many seconds.
    pub fn sees(&mut self, n: usize, is: u64, now: u64, (seconds, least): (u64, u64)) {
        let Some(row) = self.rows.get_mut(n) else {
            return;
        };
        if now < row.next || is == row.seen {
            return;
        }
        if is.saturating_sub(row.seen) > least && row.owed.is_none() {
            row.owed = Some(now);
        }
        row.seen = is;
        row.next = now.saturating_add(seconds.saturating_mul(self.second));
    }

    /// The one to be said now: who waits the longest.
    #[must_use]
    pub fn owed(&self, now: u64) -> Option<usize> {
        let all = (0..).zip(&self.rows);
        let all = all.filter_map(|(n, row)| Some((row.owed?, n)));
        all.min().filter(|_| now >= self.next).map(|(_, n)| n)
    }

    /// When there will be one, if no number grows.
    #[must_use]
    pub fn next(&self) -> u64 {
        if self.rows.iter().any(|row| row.owed.is_some()) {
            self.next
        } else {
            u64::MAX
        }
    }

    /// The `n`th was said, and arrived or not. Then the log is left alone for
    /// longer, and all others come first.
    pub fn went(&mut self, n: usize, arrived: bool, now: u64) {
        let pause = if arrived {
            self.second.checked_div(PAUSE).unwrap_or(0)
        } else {
            self.second.saturating_mul(2)
        };
        self.next = now.saturating_add(pause);
        if let Some(row) = self.rows.get_mut(n) {
            row.owed = (!arrived).then_some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Lines;

    #[test]
    fn each_line_comes_in_its_turn() {
        let mut lines: Lines<3> = Lines::new(1000);
        assert_eq!((lines.owed(0), lines.next()), (None, u64::MAX));
        // Nothing is new in a nought.
        lines.sees(0, 0, 0, (1, 0));
        lines.sees(2, 7, 1, (1, 0));
        lines.sees(1, 9, 2, (1, 0));
        lines.sees(3, 9, 2, (1, 0));
        assert_eq!((lines.owed(2), lines.next()), (Some(2), 0));
        lines.went(2, true, 5);
        assert_eq!((lines.owed(254), lines.owed(255)), (None, Some(1)));
        assert_eq!(lines.next(), 255);
        // It did not arrive, and comes after the other one.
        lines.went(1, false, 255);
        lines.sees(0, 1, 256, (1, 0));
        assert_eq!((lines.owed(2_254), lines.owed(2_255)), (None, Some(1)));
        lines.went(1, false, 2_255);
        assert_eq!(lines.owed(4_255), Some(0));
        lines.went(0, true, 4_255);
        assert_eq!(lines.owed(4_505), Some(1));
        lines.went(1, true, 4_505);
        assert_eq!((lines.owed(9_000), lines.next()), (None, u64::MAX));
    }

    #[test]
    fn a_line_is_for_what_grew_fast() {
        let mut lines: Lines<1> = Lines::new(1000);
        for (now, is, owed) in [
            (0, 10, false),
            // Too early to look again.
            (999, 99, false),
            (1_000, 20, false),
            (2_000, 31, true),
        ] {
            lines.sees(0, is, now, (1, 10));
            assert_eq!(lines.owed(now).is_some(), owed, "{now}");
        }
        lines.went(0, true, 2_000);
        lines.sees(0, 41, 3_000, (1, 10));
        assert_eq!(lines.owed(3_000), None);
        // Who was owed once stays so, since the same time.
        lines.sees(0, 60, 4_000, (1, 10));
        lines.sees(0, 61, 5_000, (1, 10));
        assert_eq!(lines.owed(5_000), Some(0));
        lines.went(0, false, 5_000);
        lines.sees(0, 80, 6_000, (1, 10));
        assert_eq!(lines.next(), 7_000);
    }
}
