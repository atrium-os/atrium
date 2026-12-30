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
//! one the same way.
//!
//! **Budgets (kernel spec §8.2).** A SchedContext may have a budget
//! and a period ([`State::configure_budget`]). Who runs and since
//! when is the cores' to know (the joined model): it says when a
//! thread begins to run ([`State::begins`]) and how long it ran
//! ([`State::charge`]). A context whose budget ended before its
//! period is out of time: its thread cannot run, and the count at
//! which the period ends is on its core's timer beside the waits'
//! deadlines; the look that finds it fills the budget.
//!
//! A core takes a thread off a moment after its budget ended, or
//! long after where the core was kept from looking. What a thread ran
//! past its budget the context owes ([`State::owes`]): it comes off
//! the budget of the next period, or, where it is more than half of
//! that, whole periods go by in which the thread does not run (review
//! finding C-B-11). So whatever a budget is overrun by, all that was run
//! since the first period began is never more than a budget for each
//! period, what is owed added.

use crate::state::{Error, Kind, ObjId, SlotRef, State};
use crate::Rights;

/// The deadline that never comes.
pub const FOREVER: u64 = u64::MAX;

/// The longest period of a budget, in counts: a period's end is a
/// count that is reached.
pub const MOST_PERIOD: u64 = 1 << 62;

/// Of a budget, the part by which it is kept how much more reserves
/// may charge for calls cut from it: a whole budget is no more than
/// 2^16 of them.
const fn cut_unit(budget: u64) -> u64 {
    (budget >> 16).saturating_add(1)
}

/// A period's budget where `owed` was run too much before it: the
/// budget, what is left of it, and what is owed still. Where more
/// than half of it would go the period goes by, and the thread has
/// none: with a sliver of time it could lose its core again before it
/// did anything, and never do anything.
const fn repaid(budget: u64, owed: u64) -> (u64, u64, u64) {
    if owed > budget / 2 {
        (budget, 0, owed.saturating_sub(budget))
    } else {
        (budget, budget.saturating_sub(owed), 0)
    }
}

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

    /// What is on the core's timer with the earliest count, and the
    /// count: a thread whose wait has a deadline, or a SchedContext
    /// that is out of time until its period ends. Of two alike, the
    /// one that came onto the timer first.
    fn earliest(&self, core: u8) -> Option<(ObjId, u64)> {
        let mut found: Option<(ObjId, (u64, u64))> = None;
        for (n, o) in self.objs.iter().enumerate() {
            let Some(until) = o.until else { continue };
            let Ok(id) = u16::try_from(n).map(ObjId) else {
                continue;
            };
            let on = match o.kind {
                Some(Kind::Thread) => self.timer_core(id),
                Some(Kind::SchedContext) => Some(o.core),
                _ => None,
            };
            if on != Some(core) {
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
    /// the time has reached end with `TimedOut`, and the
    /// SchedContexts on it whose period has ended have their budget
    /// again, the earliest first, at most [`MOST_EXPIRED`] of both
    /// together. Returns how many; with [`MOST_EXPIRED`] the timer
    /// may still stand at a count that has passed.
    ///
    /// # Errors
    /// `Internal` if the state is broken.
    pub fn expire(&mut self, core: u8) -> Result<usize, Error> {
        for ended in 0..MOST_EXPIRED {
            match self.earliest(core) {
                Some((id, until)) if until <= self.time => {
                    if self.obj(id)?.kind == Some(Kind::SchedContext) {
                        self.fill(id)?;
                    } else {
                        self.cancel_wait(id, Error::TimedOut)?;
                    }
                }
                _ => return Ok(ended),
            }
        }
        Ok(MOST_EXPIRED)
    }

    /// `SchedControl.Configure` with a budget (kernel spec §8.2): the
    /// SchedContext has `budget` counts of every `period` on `core`.
    /// Nought takes its time. The same words again change nothing.
    /// Other words are no new budget: a period that runs goes on to
    /// where it was to end. A larger budget and another length count
    /// from the next period on; of a smaller budget what was used is
    /// taken at once, and with none of it left (it is no more than
    /// what was used) the context is out of time until that end
    /// (review finding C-B-10). Where no period
    /// runs the budget is whole: also after its time was taken, which
    /// forgets the period, or where it had no end.
    ///
    /// # Errors
    /// As [`State::configure_sched`]; `BadArgument` for a budget
    /// above its period, and for a period above [`MOST_PERIOD`].
    pub fn configure_budget(
        &mut self,
        control: SlotRef,
        sched: SlotRef,
        budget: u64,
        period: u64,
        core: u8,
    ) -> Result<(), Error> {
        self.written(control, Kind::SchedControl)?;
        let scap = self.written(sched, Kind::SchedContext)?;
        if budget > period || period > MOST_PERIOD {
            return Err(Error::BadArgument);
        }
        // A first that nobody has is being handed on: it brings no
        // second along (review finding C-SC-12). While somebody has
        // the pair both stay on their core.
        let s = *self.obj(scap.obj)?;
        if s.is_first && !s.rests && s.sched.is_none() && s.lent.is_none() {
            self.cut(scap.obj)?;
        } else if s.second.is_some() && budget != 0 && s.core != core {
            return Err(Error::AlreadyMapped);
        }
        let s = self.obj(scap.obj)?;
        let same = s.budget == (budget != 0) && s.slice == Some((budget, period)) && s.core == core;
        if same {
            return Ok(());
        }
        if budget == 0 {
            self.configure_sched(control, sched, false)?;
            let s = self.obj_mut(scap.obj)?;
            s.core = core;
            s.slice = Some((0, period));
            return Ok(());
        }
        let now = self.time;
        let mut runs = s.period.filter(|end| now < *end);
        let used = s.whole.saturating_sub(s.left);
        // What was used of the running period is counted against the
        // smaller of the budget it began with and the new one. Where
        // none runs only what is owed is counted.
        let (whole, left, owes) = match (s.slice, runs, s.period) {
            (Some(_), Some(_), _) => {
                let whole = s.whole.min(budget);
                (whole, whole.saturating_sub(used), s.owes)
            }
            // Taken from the budget as that was filled, or since.
            (Some(_), None, None) => repaid(budget, used.saturating_add(s.owes)),
            // The period has ended, and nothing has looked yet.
            (Some(_), None, Some(_)) => repaid(budget, s.owes),
            (None, _, _) => (budget, budget, 0),
        };
        if left == 0 && runs.is_none() {
            runs = Some(self.time.saturating_add(period));
        }
        let bound = s.sched;
        let paired = s.second.is_some();
        let until = match runs {
            Some(end) if left == 0 && !paired => {
                let number = self.timed_waits;
                self.timed_waits = number.checked_add(1).ok_or(Error::Internal)?;
                // Out of time as one whose budget ended while it ran
                // (review finding C-B-3).
                if let Some((t, _)) = bound {
                    self.give_up(t)?;
                }
                Some((end, number))
            }
            _ => None,
        };
        if left == 0 {
            self.turns_over(scap.obj)?;
        }
        let s = self.obj_mut(scap.obj)?;
        s.budget = true;
        s.core = core;
        s.slice = Some((budget, period));
        s.left = left;
        s.whole = whole;
        s.owes = owes;
        s.cut_left = 0;
        // The last period, if there was one, ended when it did.
        s.ended = s.period.filter(|end| *end <= now).unwrap_or(s.ended);
        s.emptied = s.emptied.saturating_add(u64::from(left == 0));
        s.period = runs;
        s.until = until;
        if paired {
            // Whichever of the two is current now has less or more.
            let at = match self.obj(scap.obj)?.second {
                Some((other, _)) if self.obj(scap.obj)?.rests => other,
                _ => scap.obj,
            };
            self.obj_mut(at)?.until = None;
            self.go_on(at)?;
        }
        if let Some((t, _)) = bound {
            self.woke(t)?;
        }
        Ok(())
    }

    /// How many SchedContexts have time without an end on the core,
    /// bound to a thread or not: time that no clock takes back.
    #[must_use]
    pub fn endless_on(&self, core: u8) -> usize {
        self.objs
            .iter()
            .filter(|s| {
                s.kind == Some(Kind::SchedContext)
                    && s.budget
                    && s.slice.is_none()
                    && s.core == core
            })
            .count()
    }

    /// The budget and the period of the SchedContext, if it has a
    /// budget.
    #[must_use]
    pub fn slice_of(&self, sched: ObjId) -> Option<(u64, u64)> {
        let s = self.objs.get(usize::from(sched.0))?;
        (s.kind == Some(Kind::SchedContext)).then_some(s.slice)?
    }

    /// What is left of the SchedContext's budget. `None` for one
    /// without a budget.
    #[must_use]
    pub fn left_of(&self, sched: ObjId) -> Option<u64> {
        self.slice_of(sched)?;
        self.objs.get(usize::from(sched.0)).map(|s| s.left)
    }

    /// From here on what one run past a budget adds to what is owed
    /// is `counts` at most. The rest is counted
    /// ([`State::forgiven`]) and nobody pays it back (review finding
    /// C-B-14).
    pub const fn owe_at_most(&mut self, counts: u64) {
        self.most_owed = counts;
    }

    /// The counts run past budgets that nobody owes.
    #[must_use]
    pub const fn forgiven(&self) -> u64 {
        self.forgiven
    }

    /// How much more than its budget threads have run on the
    /// SchedContext, as far as no later budget has been cut by it
    /// yet. `None` for one without a budget.
    #[must_use]
    pub fn owes(&self, sched: ObjId) -> Option<u64> {
        self.slice_of(sched)?;
        self.objs.get(usize::from(sched.0)).map(|s| s.owes)
    }

    /// How many counts the SchedContext was charged since it was
    /// made, and how many times nothing was left of its budget.
    #[must_use]
    pub fn ran_on(&self, sched: ObjId) -> Option<(u64, u64)> {
        let s = self.objs.get(usize::from(sched.0))?;
        (s.kind == Some(Kind::SchedContext)).then_some((s.ran, s.emptied))
    }

    /// The counts run past the budgets of this SchedContext that
    /// nobody owes, since it was made.
    #[must_use]
    pub fn forgiven_on(&self, sched: ObjId) -> Option<u64> {
        let s = self.objs.get(usize::from(sched.0))?;
        (s.kind == Some(Kind::SchedContext)).then_some(s.forgiven)
    }

    /// `SchedContext.Consumed` (kernel spec §8.3): how many counts
    /// threads have run on it, what is left of its budget, how many
    /// times nothing was, and how many were run past its budgets that
    /// nobody owes, as far as the cores have counted; then whether it
    /// is the first of a pair, `None` if it is in none. Needs READ.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn consumed(&self, sched: SlotRef) -> Result<(u64, u64, u64, u64, Option<bool>), Error> {
        let cap = self.cap(sched)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::SchedContext {
            return Err(Error::WrongKind);
        }
        if !cap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        let (ran, emptied) = self.ran_on(cap.obj).ok_or(Error::Internal)?;
        let forgiven = self.forgiven_on(cap.obj).unwrap_or(0);
        let left = self.left_of(cap.obj).unwrap_or(0);
        let first = self.second_of(cap.obj).map(|(_, first, _)| first);
        Ok((ran, left, emptied, forgiven, first))
    }

    /// The count at which the period of the SchedContext that runs
    /// ends, with `true`, or at which its last one ended, with
    /// `false`. `None` for one without a budget.
    #[must_use]
    pub fn period_of(&self, sched: ObjId) -> Option<(bool, u64)> {
        self.slice_of(sched)?;
        let s = self.objs.get(usize::from(sched.0))?;
        Some(s.period.map_or((false, s.ended), |end| (true, end)))
    }

    /// The count at which the SchedContext, which is out of time, has
    /// its budget again.
    #[must_use]
    pub fn filled_at(&self, sched: ObjId) -> Option<u64> {
        self.slice_of(sched)?;
        let s = self.objs.get(usize::from(sched.0))?;
        s.until.map(|(until, _)| until)
    }

    /// The SchedContext the thread is bound to.
    #[must_use]
    pub fn sched_of(&self, thread: ObjId) -> Option<ObjId> {
        let t = self.objs.get(usize::from(thread.0))?;
        (t.kind == Some(Kind::Thread))
            .then_some(t.sched)?
            .map(|(s, _)| s)
    }

    /// The thread's SchedContext, if it has a budget.
    fn counted(&self, thread: ObjId) -> Option<ObjId> {
        let (sched, _) = self.objs.get(usize::from(thread.0))?.sched?;
        self.slice_of(sched).map(|_| sched)
    }

    /// A core begins to run the thread. Where no period of its
    /// SchedContext runs, or the one that ran has ended, there is a
    /// new one with one budget, less what was owed as it was filled:
    /// a thread that did not run through periods never has theirs
    /// summed. It started when the thread became ready, so that what
    /// the thread waited for its core puts no later period off
    /// (review finding C-SC-1), but not before the last one ended;
    /// and it starts now if it would be over by now.
    ///
    /// A budget as long as its period is a slice: only its end gives
    /// the next one, with a turn for the others.
    ///
    /// # Errors
    /// `Internal` if the counts run out.
    pub fn begins(&mut self, thread: ObjId) -> Result<(), Error> {
        let Some(sched) = self.counted(thread) else {
            return Ok(());
        };
        let now = self.time;
        let ready = self.obj(thread)?.ready_at.unwrap_or(now);
        let s = self.obj_mut(sched)?;
        let Some((budget, period)) = s.slice else {
            return Ok(());
        };
        let ended = match s.period {
            Some(end) if now < end || budget == period => return Ok(()),
            Some(end) => {
                // What is owed for calls it was cut from comes off, but
                // never more than half: the thread is on its way.
                let pays = s.owes.min(budget / 2);
                s.owes = s.owes.saturating_sub(pays);
                s.left = budget.saturating_sub(pays);
                s.whole = budget;
                end
            }
            None => s.ended,
        };
        let end = ready.max(ended).saturating_add(period);
        s.period = Some(if now < end {
            end
        } else {
            now.saturating_add(period)
        });
        Ok(())
    }

    /// The thread has run for `used` counts on a core, on the
    /// SchedContext it is bound to: [`State::charge_context`] for
    /// that.
    ///
    /// # Errors
    /// `Internal` if the counts run out.
    pub fn charge(&mut self, thread: ObjId, used: u64) -> Result<bool, Error> {
        let Some(sched) = self.counted(thread) else {
            return Ok(false);
        };
        let born = self.obj(sched)?.born;
        self.charge_context(sched, born, (used, 0))
    }

    /// A core ran a thread for `used` counts on this SchedContext,
    /// which is the one the core read when it took the thread,
    /// whatever the thread is bound to by now: a thread unbound from
    /// its time while it runs has not run for nothing. The counts are
    /// taken from what is left of the budget, and what is more than
    /// that is owed, up to a bound ([`State::owe_at_most`]) and the
    /// `waited` counts of them for which a call of the thread's kept
    /// the core waiting for others. Returns whether the
    /// budget has ended, and the thread is to leave the core. If the
    /// period has ended as well the budget is filled and the
    /// next period starts when a thread next runs on it; otherwise
    /// the context is out of time until the period ends, on its
    /// core's timer. Nothing is done for a context that is gone or
    /// has no budget any more.
    ///
    /// # Errors
    /// `Internal` if the counts run out.
    pub fn charge_context(
        &mut self,
        sched: ObjId,
        born: u64,
        (used, waited): (u64, u64),
    ) -> Result<bool, Error> {
        let there = self.objs.get(usize::from(sched.0));
        if !there.is_some_and(|s| s.kind == Some(Kind::SchedContext) && s.born == born) {
            return Ok(false);
        }
        let (now, most_owed) = (self.time, self.most_owed);
        let s = self.obj_mut(sched)?;
        s.ran = s.ran.saturating_add(used);
        // A budget of nought: its time was taken while the thread ran.
        let Some((_, period)) = s.slice.filter(|(budget, _)| *budget != 0) else {
            return Ok(false);
        };
        let over = used.saturating_sub(s.left);
        let owed = over.min(most_owed.saturating_add(waited));
        let gone = over.saturating_sub(owed);
        s.forgiven = s.forgiven.saturating_add(gone);
        s.owes = s.owes.saturating_add(owed);
        s.left = s.left.saturating_sub(used);
        let (left, until) = (s.left, s.until);
        self.forgiven = self.forgiven.saturating_add(gone);
        if left != 0 {
            return Ok(false);
        }
        // Out of time already: another core ran it out.
        if until.is_some() {
            return Ok(true);
        }
        self.turns_over(sched)?;
        let s = self.obj_mut(sched)?;
        s.emptied = s.emptied.saturating_add(1);
        // Used up before a period began, by a core that still counted
        // on it: one begins, and it is out of time for that.
        let end = *s.period.get_or_insert(now.saturating_add(period));
        match end {
            // One of a pair: the other goes on, or the thread is held
            // until the earlier of the two is filled. One that rests
            // by now is looked at when it is asked for.
            end if now < end && self.obj(sched)?.second.is_some() => {
                if !self.obj(sched)?.rests {
                    self.go_on(sched)?;
                }
            }
            end if now < end => {
                let number = self.timed_waits;
                self.timed_waits = number.checked_add(1).ok_or(Error::Internal)?;
                self.obj_mut(sched)?.until = Some((end, number));
                // Out of time for as long as SchedControl chose the
                // period: the thread bound to it gives its revoke
                // up, as one that is suspended does, and whoever
                // waits for that memory makes the revoke again
                // (review finding C-B-3).
                if let Some((t, _)) = self.obj(sched)?.sched {
                    self.give_up(t)?;
                }
            }
            _ => self.fill(sched)?,
        }
        Ok(true)
    }

    /// `server` had the time of `sched`, or waits further along for one
    /// that had, and the call was cut off. What its reserve spends
    /// until it comes to receive again is owed by `sched`, up to one
    /// budget of either (kernel spec §6.2e). Time without an end owes
    /// nothing.
    pub(crate) fn cut_off(&mut self, server: ObjId, sched: ObjId) -> Result<(), Error> {
        let budget = |id: ObjId| self.slice_of(id).map_or(0, |(budget, _)| budget);
        let t = self.obj(server)?;
        let Some((reserve, _)) = t.reserve else {
            return Ok(());
        };
        let (whole, most) = (budget(sched), budget(reserve));
        if whole == 0 || most == 0 {
            return Ok(());
        }
        let parts = whole.min(most).div_ceil(cut_unit(whole));
        let s = self.obj_mut(sched)?;
        let more = u64::from(s.cut_left).saturating_add(parts);
        s.cut_left = u16::try_from(more).unwrap_or(u16::MAX);
        let born = s.born;
        self.obj_mut(server)?.cut_for = Some((sched, born));
        Ok(())
    }

    /// What a core that takes the thread on `counted` is to charge
    /// besides: the time the call was cut from that the thread
    /// goes on with, if `counted` is its reserve.
    #[must_use]
    pub fn cut_for(&self, thread: ObjId, counted: (ObjId, u64)) -> Option<(ObjId, u64)> {
        let t = self.objs.get(usize::from(thread.0))?;
        t.cut_for.filter(|_| t.reserve == Some(counted))
    }

    /// The mark of a thread, and what more reserves may charge a
    /// SchedContext. For checkers.
    #[must_use]
    pub fn cut_words(&self, id: ObjId) -> Option<(Option<(ObjId, u64)>, u16)> {
        self.objs
            .get(usize::from(id.0))
            .map(|o| (o.cut_for, o.cut_left))
    }

    /// The reserve was charged `used` counts, run for a call that was
    /// cut from the time `owner` names: that time owes them, as far as
    /// it is there and has not paid enough for such calls. Its next
    /// budgets repay it. Once it has, the server goes on for nobody.
    ///
    /// # Errors
    /// `Internal` if the reserve's thread is none.
    pub fn owes_for_cut(
        &mut self,
        owner: (ObjId, u64),
        reserve: (ObjId, u64),
        used: u64,
    ) -> Result<(), Error> {
        let there = self.objs.get(usize::from(owner.0 .0));
        let Some(s) = there.filter(|s| s.kind == Some(Kind::SchedContext) && s.born == owner.1)
        else {
            return Ok(());
        };
        let Some((budget, _)) = s.slice.filter(|(budget, _)| *budget != 0) else {
            return Ok(());
        };
        let unit = cut_unit(budget);
        let owed = used.min(u64::from(s.cut_left).saturating_mul(unit));
        let parts = u16::try_from(owed.div_ceil(unit)).map_err(|_| Error::Internal)?;
        let s = self.obj_mut(owner.0)?;
        s.owes = s.owes.saturating_add(owed);
        s.ran = s.ran.saturating_add(owed);
        s.cut_left = s.cut_left.saturating_sub(parts);
        if s.cut_left != 0 {
            return Ok(());
        }
        let r = self.objs.get(usize::from(reserve.0 .0));
        let of = r.filter(|r| r.kind == Some(Kind::SchedContext) && r.born == reserve.1);
        if let Some((server, _)) = of.and_then(|r| r.reserve) {
            let t = self.obj_mut(server)?;
            t.cut_for = t.cut_for.filter(|on| *on != owner);
        }
        Ok(())
    }

    /// How many turns of its level the thread has yet to give up, or, as
    /// a caller that lent its time, will have. For checkers.
    #[must_use]
    pub fn turns_owed(&self, thread: ObjId) -> u8 {
        let of = |id: ObjId| self.objs.get(usize::from(id.0)).map_or(0, |o| o.turns_owed);
        let time = self.sched_of(thread);
        time.map_or(0, of).max(of(thread))
    }

    /// A budget came to its end: whoever waits in a call with that time
    /// at another level than who has it, owes a turn of its level: one
    /// for each budget that ended while others of that level waited
    /// for the core, and one in any case (kernel spec §8.3).
    pub(crate) fn turns_over(&mut self, sched: ObjId) -> Result<(), Error> {
        // Who has the time is behind the others of its level already.
        let holder = self.obj(sched)?.sched.map(|(t, _)| t);
        let behind = match holder {
            Some(t) => Some(self.obj(t)?.level),
            None => None,
        };
        let core = self.obj(sched)?.core;
        for caller in self.lenders(sched)?.into_iter().flatten() {
            let level = self.obj(caller)?.level;
            if Some(level) == behind {
                continue;
            }
            let there =
                |o: &crate::state::Obj| o.level == level && o.queued.is_some_and(|q| q.0 == core);
            let waited = self.objs.iter().any(there);
            let o = self.obj_mut(caller)?;
            o.turns_owed = if waited {
                o.turns_owed.saturating_add(1)
            } else {
                o.turns_owed.max(1)
            };
        }
        Ok(())
    }

    /// The SchedContext has its budget again, less what it owes; the
    /// next period starts when its thread is next ready and runs. One that owes more
    /// than half a budget has none of this one: its period starts now
    /// and goes by without the thread.
    pub(crate) fn fill(&mut self, sched: ObjId) -> Result<(), Error> {
        let now = self.time;
        let number = self.timed_waits;
        let s = self.obj_mut(sched)?;
        let Some((budget, period)) = s.slice else {
            return Err(Error::Internal);
        };
        (s.whole, s.left, s.owes) = repaid(budget, s.owes);
        if s.left == 0 {
            self.turns_over(sched)?;
            let s = self.obj_mut(sched)?;
            s.emptied = s.emptied.saturating_add(1);
            let end = now.saturating_add(period);
            s.period = Some(end);
            s.until = None;
            // One of a pair: the other may have time, or be filled
            // before it. One that rests is on no timer.
            if s.second.is_some() {
                if !s.rests {
                    self.go_on(sched)?;
                }
                return Ok(());
            }
            s.until = Some((end, number));
            let bound = s.sched;
            self.timed_waits = number.checked_add(1).ok_or(Error::Internal)?;
            if let Some((t, _)) = bound {
                self.give_up(t)?;
            }
            return Ok(());
        }
        s.ended = s.period.take().ok_or(Error::Internal)?;
        s.until = None;
        if let Some((t, _)) = s.sched {
            self.woke(t)?;
        }
        Ok(())
    }
}
