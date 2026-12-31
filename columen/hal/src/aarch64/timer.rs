//! A core's virtual timer, as the kernel asks for it and as the core
//! writes it (`CNTV_CTL_EL0`, `CNTV_CVAL_EL0`): what is asked is only
//! noted, and written as the last thing before the core leaves for a
//! program or waits (review finding C-B-16, as x86-64's
//! `Machine::leaves`), never nearer than the least lead.
//!
//! A timer that is not wanted is written off, `ENABLE` clear: left on,
//! its level interrupt would stay asserted after it fired, a `WFI` would
//! end at once and spin, and a later acknowledge would find an
//! interrupt nobody expects (review of 04bfe1a43, Low).

/// `CNTV_CTL_EL0.ENABLE`.
pub const ENABLE: u64 = 1;
/// `CNTV_CTL_EL0.ISTATUS`: the condition is met.
pub const ISTATUS: u64 = 1 << 2;

/// What the core writes as it leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    /// `CNTV_CTL_EL0` with `ENABLE` clear.
    Off,
    /// `CNTV_CVAL_EL0` with this count, then `CNTV_CTL_EL0` with
    /// `ENABLE` set and nothing masked. The count itself, 64 bits, not a
    /// lead from the write as `CNTV_TVAL_EL0` takes: that is a signed
    /// 32-bit value, 2.1 s at the 1 GHz of Armv8.6 on, so a longer wait
    /// would wake the core every 2 s as early (kernel thread's review of
    /// a62e0c9f9, Low).
    At(u64),
}

/// Where the timer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Off on the processor, and nothing asked since.
    Off,
    /// Set on the processor, for this count.
    Set(u64),
}

/// One core's timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timer {
    state: State,
    asked: Option<Option<u64>>,
    least: u64,
    raised: u64,
}

impl Timer {
    /// Off, with the least lead the boot measured.
    #[must_use]
    pub const fn new(least: u64) -> Timer {
        Timer {
            state: State::Off,
            asked: None,
            least,
            raised: 0,
        }
    }

    /// The kernel asks for the timer at `at`, or for none
    /// (`Hardware::timer`): noted only.
    pub const fn ask(&mut self, at: Option<u64>) {
        self.asked = Some(at);
    }

    /// It fired, and the core cleared its condition by writing it off:
    /// nothing is set on the processor any more.
    pub const fn fired(&mut self) {
        self.state = State::Off;
    }

    /// Whether it is set on the processor: whether an interrupt of it
    /// may come.
    #[must_use]
    pub const fn set(&self) -> bool {
        matches!(self.state, State::Set(_))
    }

    /// Whether it will be set once the core leaves: what the kernel
    /// asked last, or as it is if it asked nothing since.
    #[must_use]
    pub const fn will_be_set(&self) -> bool {
        match self.asked {
            Some(at) => at.is_some(),
            None => self.set(),
        }
    }

    /// How often a count the kernel asked for was nearer than the
    /// least lead when the core left, so that it was set for the least
    /// lead instead and fires at once after the program's first
    /// instruction: arm64's count of what x86-64 counts as taken back
    /// (`Machine::taken_back`), the same word for C-B-16's measures.
    #[must_use]
    pub const fn raised(&self) -> u64 {
        self.raised
    }

    /// The core leaves at `now`: what to write, if anything. A timer
    /// asked off is written off whether or not its count has passed,
    /// since the processor may not have seen that it has.
    pub fn leaves(&mut self, now: u64) -> Option<Write> {
        match self.asked.take()? {
            None => {
                let was = self.state;
                self.state = State::Off;
                (was != State::Off).then_some(Write::Off)
            }
            Some(at) => {
                let ahead = at.saturating_sub(now);
                if ahead < self.least {
                    self.raised = self.raised.saturating_add(1);
                }
                let at = now.saturating_add(ahead.max(self.least));
                self.state = State::Set(at);
                Some(Write::At(at))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Never nearer than the least lead from the moment the core
    /// leaves, and as far as asked: no cut at 32 bits.
    #[test]
    fn a_timer_leaves_the_program_the_least_time() {
        for (asked, at, raised) in [
            (100, 1_030, 1),
            (1_029, 1_030, 1),
            (1_030, 1_030, 0),
            (5_000, 5_000, 0),
            (1 << 40, 1 << 40, 0),
            (u64::MAX, u64::MAX, 0),
        ] {
            let mut t = Timer::new(30);
            t.ask(Some(asked));
            assert_eq!(t.leaves(1_000), Some(Write::At(at)), "{asked}");
            assert!(t.set());
            assert_eq!(t.raised(), raised, "{asked}");
            // Nothing asked since: nothing written.
            assert_eq!(t.leaves(1_010), None);
        }
    }

    /// One not wanted is written off, once; one off is not written
    /// again; one that fired is off.
    #[test]
    fn a_timer_not_wanted_is_written_off() {
        let mut t = Timer::new(30);
        t.ask(None);
        assert!(!t.will_be_set());
        assert_eq!(t.leaves(0), None, "off already");
        t.ask(Some(500));
        assert!(t.will_be_set() && !t.set());
        assert_eq!(t.leaves(0), Some(Write::At(500)));
        assert!(t.will_be_set());
        t.ask(None);
        assert_eq!(t.leaves(600), Some(Write::Off), "even past its count");
        assert!(!t.set());
        t.ask(None);
        assert_eq!(t.leaves(700), None);
        t.ask(Some(800));
        let _ = t.leaves(700);
        t.fired();
        assert!(!t.set());
        t.ask(None);
        assert_eq!(t.leaves(900), None, "the core wrote it off as it fired");
    }
}
