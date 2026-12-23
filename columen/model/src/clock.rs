//! Time (kernel spec §8.1).
//!
//! One time base: the count of the processor's counter, which only
//! goes up ([`State::advance`]). Nothing here turns counts into
//! seconds, and nothing knows a date.
//!
//! - **A wait may have a deadline**, an absolute count
//!   ([`State::wait_until`]). A thread has one for exactly as long as
//!   the wait it was given with lasts: whatever ends the wait ends
//!   the deadline in the same step.
//! - **Each core has a timer**, and a deadline is on the timer of the
//!   core its thread's time is on ([`State::timer_core`]). The timer
//!   stands at the earliest deadline there ([`State::timer_of`]).
//! - **Time passing ends no wait by itself.** A wait whose deadline
//!   has passed ends when its core's timer is looked at
//!   ([`State::expire`]), with `TimedOut`, as a cancellation ends it.
//!   One look ends at most [`MOST_EXPIRED`] waits, the earliest
//!   first: how many threads wait with a deadline is theirs to
//!   choose, and no look may cost what they chose (review finding
//!   C-T-1). The timer then still stands at a count that has passed,
//!   and is looked at again.
//! - **Bits win.** A signal that comes before the look ends the wait
//!   with the bits, deadline passed or not.
//!
//! Only `Wait` takes a deadline here; `Recv` and `Call` are to take
//! one the same way. The end of a running thread's budget, the other
//! thing a core's timer is set for, is not modelled yet.

use crate::state::{Error, Kind, ObjId, State};

/// The deadline that never comes.
pub const FOREVER: u64 = u64::MAX;

/// How many waits one look at a core's timer ends at most.
pub const MOST_EXPIRED: usize = 2;

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// The count of the time counter.
    #[must_use]
    pub const fn now(&self) -> u64 {
        self.time
    }

    /// Time passes: the counter stands at `to`.
    ///
    /// # Errors
    /// `Internal` for a count below the present one: the counter
    /// never goes back.
    pub fn advance(&mut self, to: u64) -> Result<(), Error> {
        if to < self.time {
            return Err(Error::Internal);
        }
        self.time = to;
        Ok(())
    }

    /// The wait the thread has just begun has this deadline.
    pub(crate) fn wait_has_deadline(&mut self, thread: ObjId, until: u64) -> Result<(), Error> {
        if until == FOREVER {
            self.obj_mut(thread)?.until = None;
            return Ok(());
        }
        let number = self.timed_waits;
        self.timed_waits = number.checked_add(1).ok_or(Error::Internal)?;
        self.obj_mut(thread)?.until = Some((until, number));
        Ok(())
    }

    /// The deadline of the wait the thread is in, if that has one.
    #[must_use]
    pub fn deadline_of(&self, thread: ObjId) -> Option<u64> {
        let t = self.objs.get(usize::from(thread.0))?;
        if t.kind != Some(Kind::Thread) {
            return None;
        }
        t.until.map(|(until, _)| until)
    }

    /// The core whose timer the thread's deadline is on: the core its
    /// time is on, and for a thread bound to no SchedContext the core
    /// of the last one it had.
    #[must_use]
    pub fn timer_core(&self, thread: ObjId) -> Option<u8> {
        let t = self.objs.get(usize::from(thread.0))?;
        if t.kind != Some(Kind::Thread) {
            return None;
        }
        Some(self.home_of(thread).unwrap_or(t.timed))
    }

    /// The thread on the core's timer whose deadline is the earliest,
    /// and the deadline; of two alike, the one whose wait began
    /// first.
    fn earliest(&self, core: u8) -> Option<(ObjId, u64)> {
        let mut found: Option<(ObjId, (u64, u64))> = None;
        for (n, o) in self.objs.iter().enumerate() {
            let (Some(Kind::Thread), Some(until)) = (o.kind, o.until) else {
                continue;
            };
            let Ok(id) = u16::try_from(n).map(ObjId) else {
                continue;
            };
            if self.timer_core(id) != Some(core) {
                continue;
            }
            if found.is_none_or(|(_, least)| until < least) {
                found = Some((id, until));
            }
        }
        found.map(|(id, (until, _))| (id, until))
    }

    /// Where the core's timer stands: the earliest deadline on it.
    /// `None` with no deadline there.
    #[must_use]
    pub fn timer_of(&self, core: u8) -> Option<u64> {
        self.earliest(core).map(|(_, until)| until)
    }

    /// The core's timer is looked at: the waits on it whose deadline
    /// the time has reached end with `TimedOut`, the earliest first,
    /// at most [`MOST_EXPIRED`] of them. Returns how many ended; with
    /// [`MOST_EXPIRED`] the timer may still stand at a count that has
    /// passed.
    ///
    /// # Errors
    /// `Internal` if the state is broken.
    pub fn expire(&mut self, core: u8) -> Result<usize, Error> {
        for ended in 0..MOST_EXPIRED {
            match self.earliest(core) {
                Some((thread, until)) if until <= self.time => {
                    self.cancel_wait(thread, Error::TimedOut)?;
                }
                _ => return Ok(ended),
            }
        }
        Ok(MOST_EXPIRED)
    }
}
