//! The rate of the processor's time counter, measured against the
//! power management timer where the processor does not say it
//! (hardware layer design §5c, H4-6). The arithmetic and the loop;
//! the two clocks are the caller's.

/// How often the power management timer counts in a second, on every
/// machine that has one.
pub const PM_HZ: u64 = 3_579_545;

/// How long one measurement lasts, in counts of that timer: 50 ms.
pub const WINDOW: u32 = 178_977;

/// How far apart two measurements may be and still be believed: one
/// part in this many.
pub const AGREE: u64 = 1000;

/// How many counts the timer made from `before` to `after`, counting
/// with 32 bits or with 24, where it goes round.
#[must_use]
pub const fn counted(before: u32, after: u32, wide: bool) -> u32 {
    let gone = after.wrapping_sub(before);
    if wide {
        gone
    } else {
        gone & 0x00ff_ffff
    }
}

/// The rate of a counter that made `counter` counts while the power
/// management timer made `timer`. None for no time at all or a rate
/// too large to say.
#[must_use]
pub fn rate(timer: u32, counter: u64) -> Option<u64> {
    let scaled = u128::from(counter).checked_mul(u128::from(PM_HZ))?;
    let hz = scaled.checked_div(u128::from(timer))?;
    u64::try_from(hz).ok().filter(|hz| *hz != 0)
}

/// Whether two rates are within one part in [`AGREE`] of each other.
#[must_use]
pub fn agree(a: u64, b: u64) -> bool {
    let apart = a.abs_diff(b);
    apart
        .checked_mul(AGREE)
        .is_some_and(|scaled| scaled <= a.max(b))
}

/// The two clocks, as the processor reads them.
pub trait Clocks {
    /// The power management timer's count.
    fn timer(&mut self) -> u32;
    /// The time counter.
    fn counter(&mut self) -> u64;
}

/// How many looks are made first, to learn how long a look takes.
pub const TRIALS: u32 = 32;

/// How many times the shortest look a look may take and still be
/// believed.
pub const SLACK: u64 = 4;

/// One look at the timer, with the time counter read before it and
/// after it.
struct Look {
    timer: u32,
    /// The time counter half way between its two readings.
    at: u64,
    /// How far the time counter went between them.
    took: u64,
}

fn look(clocks: &mut impl Clocks) -> Option<Look> {
    let before = clocks.counter();
    let timer = clocks.timer();
    let took = clocks.counter().checked_sub(before)?;
    Some(Look {
        timer,
        at: before.checked_add(took.checked_div(2)?)?,
        took,
    })
}

/// How long a look may take: [`SLACK`] times the shortest of
/// [`TRIALS`]. A longer one had the processor taken away inside it
/// (by the firmware, or by a hypervisor), and its two clocks were
/// not read at the same time. None where the time counter stands or
/// goes backwards.
fn bound(clocks: &mut impl Clocks) -> Option<u64> {
    let mut least = u64::MAX;
    for _ in 0..TRIALS {
        least = least.min(look(clocks)?.took);
    }
    if least == 0 {
        return None;
    }
    Some(least.saturating_mul(SLACK))
}

/// One measurement: from a count of the timer just made to the first
/// count at least [`WINDOW`] later, how far the time counter went.
/// Both ends are looks no longer than `tight`. `looks` bounds each
/// of the two waits: a timer that does not count gives none.
fn once(clocks: &mut impl Clocks, wide: bool, looks: u32, tight: u64) -> Option<u64> {
    // Begin at a count's edge, so that the timer's own grain is not
    // counted at both ends.
    let mut last = look(clocks)?.timer;
    let mut left = looks;
    let from = loop {
        left = left.checked_sub(1)?;
        let now = look(clocks)?;
        if now.timer != last && now.took <= tight {
            break now;
        }
        // No edge yet, or one that was not seen closely: the next.
        last = now.timer;
    };
    let mut left = looks;
    loop {
        left = left.checked_sub(1)?;
        let now = look(clocks)?;
        let gone = counted(from.timer, now.timer, wide);
        // Twice the window: the timer was not looked at closely for
        // so long that it may have gone round unseen.
        if gone >= WINDOW.saturating_mul(2) {
            return None;
        }
        if gone >= WINDOW && now.took <= tight {
            return rate(gone, now.at.checked_sub(from.at)?);
        }
    }
}

/// The rate of the time counter: the mean of two measurements that
/// agree, out of at most three. The processor being taken away in
/// the middle of a measurement changes nothing, since both clocks
/// count through it; taken away inside a look at either end, the
/// look is not used. None if the timer does not count, the time
/// counter stands or went backwards, or no two measurements agree:
/// the caller then has no rate, and says so.
#[must_use]
pub fn measure(clocks: &mut impl Clocks, wide: bool, looks: u32) -> Option<u64> {
    let tight = bound(clocks)?;
    let a = once(clocks, wide, looks, tight);
    let b = once(clocks, wide, looks, tight);
    let pair = |x: Option<u64>, y: Option<u64>| match (x, y) {
        (Some(x), Some(y)) if agree(x, y) => Some(x.midpoint(y)),
        _ => None,
    };
    if let Some(hz) = pair(a, b) {
        return Some(hz);
    }
    let c = once(clocks, wide, looks, tight);
    pair(a, c).or_else(|| pair(b, c))
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;

    /// A machine whose time counter makes `hz` counts a second and
    /// where each look at a clock takes `step` nanoseconds.
    struct Machine {
        nanos: u64,
        step: u64,
        hz: u64,
        /// Where the timer's count began.
        offset: u32,
        wide: bool,
        /// The timer stands still.
        stuck: bool,
        /// From this time on, for this long, nothing looks at any
        /// clock: the processor was taken away.
        away: Option<(u64, u64)>,
        /// And once more.
        again: Option<(u64, u64)>,
        /// It is taken away only just before the timer is read.
        at_timer: bool,
        /// From this time on the time counter has another rate.
        then: Option<(u64, u64)>,
        looks: u64,
    }

    impl Machine {
        fn new(hz: u64, step: u64, wide: bool, offset: u32) -> Machine {
            Machine {
                nanos: 0,
                step,
                hz,
                offset,
                wide,
                stuck: false,
                away: None,
                again: None,
                at_timer: false,
                then: None,
                looks: 0,
            }
        }
        fn pass(&mut self, timer: bool) {
            self.looks += 1;
            self.nanos += self.step;
            if let Some((at, long)) = self.away {
                if self.nanos >= at && (timer || !self.at_timer) {
                    self.nanos += long;
                    self.away = self.again.take();
                }
            }
        }
    }

    impl Clocks for Machine {
        fn timer(&mut self) -> u32 {
            self.pass(true);
            if self.stuck {
                return self.offset;
            }
            let count = (u128::from(self.nanos) * u128::from(PM_HZ) / 1_000_000_000) as u64;
            let count = (count as u32).wrapping_add(self.offset);
            if self.wide {
                count
            } else {
                count & 0x00ff_ffff
            }
        }
        fn counter(&mut self) -> u64 {
            self.pass(false);
            let (first, rest) = match self.then {
                Some((at, hz)) if self.nanos > at => (at, (self.nanos - at, hz)),
                _ => (self.nanos, (0, 0)),
            };
            ((u128::from(first) * u128::from(self.hz) + u128::from(rest.0) * u128::from(rest.1))
                / 1_000_000_000) as u64
        }
    }

    #[test]
    fn counts_go_round_at_the_timers_width() {
        assert_eq!(counted(5, 9, true), 4);
        assert_eq!(counted(0xffff_fff0, 0x10, true), 0x20);
        assert_eq!(counted(0x00ff_fff0, 0x10, false), 0x20);
        // A timer of 24 bits has nothing above them, whatever is read.
        assert_eq!(counted(0xab00_0005, 0xcd00_0009, false), 4);
        assert_eq!(counted(9, 5, false), 0x00ff_fffc);
    }

    #[test]
    fn the_rate_is_the_counters_counts_for_the_timers_time() {
        // One second of the timer.
        assert_eq!(rate(PM_HZ as u32, 4_400_000_000), Some(4_400_000_000));
        assert_eq!(
            rate(WINDOW, 150_000_000),
            Some(150_000_000 * PM_HZ / u64::from(WINDOW))
        );
        assert_eq!(rate(0, 1), None);
        assert_eq!(rate(1, 0), None);
        assert_eq!(rate(1, u64::MAX), None);
        assert!(agree(3_000_000_000, 3_000_000_000));
        assert!(agree(3_000_000_000, 3_002_999_999));
        assert!(agree(3_002_999_999, 3_000_000_000));
        assert!(!agree(3_000_000_000, 3_003_100_000));
        assert!(!agree(1, u64::MAX));
    }

    #[test]
    fn the_measured_rate_is_the_machines_within_a_part_in_ten_thousand() {
        for hz in [1_000_000_000u64, 2_994_373_000, 4_400_000_123] {
            for (wide, offset) in [
                (true, 0u32),
                (true, u32::MAX - 100_000),
                (false, 0),
                // Goes round in the first measurement, and in the
                // second.
                (false, 0x00ff_ffff - 100_000),
                (false, 0x00ff_ffff - WINDOW - 100_000),
            ] {
                for step in [40u64, 300, 2_000] {
                    let mut m = Machine::new(hz, step, wide, offset);
                    let measured = measure(&mut m, wide, u32::MAX)
                        .unwrap_or_else(|| panic!("{hz} {wide} {offset} {step}"));
                    assert!(
                        measured.abs_diff(hz) * 10_000 <= hz,
                        "{measured} for {hz} ({wide}, {offset}, {step})"
                    );
                    // Two windows of 50 ms and no more.
                    assert!(
                        m.nanos > 100_000_000 && m.nanos < 101_500_000,
                        "{}",
                        m.nanos
                    );
                }
            }
        }
    }

    #[test]
    fn a_timer_or_a_counter_that_stands_gives_no_rate_and_the_wait_ends() {
        let mut m = Machine::new(3_000_000_000, 300, true, 0);
        m.stuck = true;
        assert_eq!(measure(&mut m, true, 10_000), None);
        // Three measurements of one wait each, three clocks a look.
        assert!(
            m.looks <= 3 * (3 * 10_001 + u64::from(TRIALS)),
            "{}",
            m.looks
        );
        // Too few looks for a window: none, and it ends.
        let mut m = Machine::new(3_000_000_000, 300, true, 0);
        assert_eq!(measure(&mut m, true, 1_000), None);
        // A time counter that does not count.
        let mut m = Machine::new(0, 300, true, 0);
        assert_eq!(measure(&mut m, true, u32::MAX), None);
        assert_eq!(m.looks, 3 * u64::from(TRIALS));
    }

    /// The processor is taken away once, for 5 microseconds, 2 ms or
    /// 60 ms, at every kind of place: between the readings of a look
    /// at either end of any window, or in the middle. There is a
    /// rate every time, and it is the machine's.
    #[test]
    fn a_processor_taken_away_once_does_not_spoil_the_rate() {
        let hz = 3_000_000_000u64;
        for long in [5_000u64, 2_000_000, 60_000_000] {
            // Every 613 ns over the first edge and the first window's
            // end, where a look is 900 ns long, and coarser between.
            let near = (0..400).map(|n| n * 613);
            let end = (0..400).map(|n| 49_900_000 + n * 613);
            let coarse = (0..160).map(|n| n * 1_000_003);
            for at in near.chain(end).chain(coarse) {
                let mut m = Machine::new(hz, 300, true, 0);
                m.away = Some((at, long));
                let measured = measure(&mut m, true, u32::MAX)
                    .unwrap_or_else(|| panic!("no rate with {long} ns away at {at}"));
                assert!(
                    measured.abs_diff(hz) * 10_000 <= hz,
                    "{measured} with {long} ns away at {at}"
                );
            }
        }
    }

    /// One measurement with the processor taken away for 2 ms
    /// between the first reading of the counter and the reading of
    /// the timer, in the look that finds the first edge or the one
    /// that closes the window: that look is not used, and the rate
    /// is right. (Used, it would be 2 % out; and the same loss in two
    /// measurements would make two that agree.)
    #[test]
    fn a_look_the_processor_was_taken_away_in_is_not_used() {
        let hz = 3_000_000_000u64;
        for at in [1_000u64, 49_900_000] {
            let mut m = Machine::new(hz, 300, true, 0);
            let tight = bound(&mut m).unwrap();
            assert_eq!(tight, SLACK * 1_800);
            let began = m.nanos;
            m.away = Some((began + at, 2_000_000));
            m.at_timer = true;
            let measured = once(&mut m, true, u32::MAX, tight).unwrap();
            assert!(m.away.is_none());
            assert!(measured.abs_diff(hz) * 10_000 <= hz, "{measured} at {at}");
        }
    }

    /// A time counter that changes its rate by one part in a hundred
    /// in the middle of the second measurement: no two of the three
    /// agree, and there is no rate rather than a mean of two that
    /// differ.
    #[test]
    fn measurements_that_differ_give_no_rate() {
        let mut m = Machine::new(3_000_000_000, 300, true, 0);
        m.then = Some((75_000_000, 3_030_000_000));
        assert_eq!(measure(&mut m, true, u32::MAX), None);
        // And it took three windows to say so.
        assert!(
            m.nanos > 150_000_000 && m.nanos < 152_000_000,
            "{}",
            m.nanos
        );
    }

    /// Taken away in two of three windows' closing looks for longer
    /// than a window: no two measurements, and no rate.
    #[test]
    fn two_measurements_lost_give_no_rate() {
        let mut m = Machine::new(3_000_000_000, 300, true, 0);
        m.away = Some((20_000_000, 120_000_000));
        m.again = Some((200_000_000, 120_000_000));
        assert_eq!(measure(&mut m, true, u32::MAX), None);
    }
}
