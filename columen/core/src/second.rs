//! A second SchedContext (kernel spec §8.4; the rules are the
//! model's, `columen-model/src/second.rs`).
//!
//! The two of a pair name each other, in the word that names the
//! thread of a reserve, and a flag says which of them rests. The one
//! that does not has the pair's place: it is bound, lent and on the
//! timer as any SchedContext is, and nothing else in the kernel asks
//! whether it is one of two. The other is nobody's and on no timer.
//! [`Kernel::trade`] moves the place, in work that the depth of a
//! lend bounds.

use crate::handle::Header;
use crate::kernel::{Kernel, SlotName, Stop};
use crate::layout::sched;
use crate::lend::MAX_LEND_DEPTH;
use crate::mem::{Fault, Mem};
use columen_abi::{Error, ObjectType};

impl<M: Mem> Kernel<M> {
    /// `SchedControl.SetSecond`: `first` names `second` from now on,
    /// or none. Needs the write right on the control and on the
    /// contexts. That there is no link to end is no error.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `BadArgument` for one context twice, two on different cores,
    /// or a second named as the first of a link to end;
    /// `AlreadyMapped` if either is linked, the first is a reserve,
    /// or the second is bound, lent or a reserve; `NotConfigured` if
    /// either has no time.
    pub fn set_second(
        &mut self,
        control: SlotName,
        first: SlotName,
        second: Option<SlotName>,
    ) -> Result<(), Stop> {
        self.written(control, ObjectType::SchedControl)?;
        let f = self.written(first, ObjectType::SchedContext)?.object;
        let linked = f.second(&self.mem, self.keys)?.is_some();
        let Some(second) = second else {
            if linked && !self.sched_flag(f, sched::FIRST)? {
                return Err(Error::BadArgument.into());
            }
            return Ok(self.cut(f)?);
        };
        let s = self.written(second, ObjectType::SchedContext)?.object;
        if f == s || f.sched_core(&self.mem)? != s.sched_core(&self.mem)? {
            return Err(Error::BadArgument.into());
        }
        if linked
            || s.second(&self.mem, self.keys)?.is_some()
            || f.reserve(&self.mem, self.keys)?.is_some()
            || s.reserve(&self.mem, self.keys)?.is_some()
            || s.sched(&self.mem, self.keys)?.is_some()
            || s.lent(&self.mem, self.keys)?.is_some()
        {
            return Err(Error::AlreadyMapped.into());
        }
        if !f.has_time(&self.mem)? || !s.has_time(&self.mem)? {
            return Err(Error::NotConfigured.into());
        }
        f.set_reserve(&mut self.mem, Some(s))?;
        s.set_reserve(&mut self.mem, Some(f))?;
        // A pair is one maker's time.
        let number = f.number(&self.mem)?;
        s.set_number(&mut self.mem, number)?;
        self.set_sched_flag(f, sched::FIRST, true)?;
        self.set_sched_flag(s, sched::RESTS, true)?;
        self.timer_remove(s)?;
        Ok(self.go_on(f)?)
    }

    /// The other of the pair the SchedContext is in, whether this one
    /// is the first, and whether it is the current one. For checkers.
    ///
    /// # Errors
    /// As [`Header::second`].
    pub fn second_of(&self, s: Header) -> Result<Option<(Header, bool, bool)>, Fault> {
        let Some(other) = s.second(&self.mem, self.keys)? else {
            return Ok(None);
        };
        let first = self.sched_flag(s, sched::FIRST)?;
        Ok(Some((other, first, !self.rests(s)?)))
    }

    /// Whether the SchedContext is the one of a pair that rests.
    pub(crate) fn rests(&self, s: Header) -> Result<bool, Fault> {
        self.sched_flag(s, sched::RESTS)
    }

    /// Whether the thread is bound to the SchedContext named so, or
    /// to the other of its pair.
    pub(crate) fn has_of(&self, t: Header, on: (u64, u64)) -> Result<bool, Fault> {
        let Some(s) = t.sched(&self.mem, self.keys)? else {
            return Ok(false);
        };
        if self.stamped(s)? == on {
            return Ok(true);
        }
        match s.second(&self.mem, self.keys)? {
            Some(other) => Ok(self.stamped(other)? == on),
            None => Ok(false),
        }
    }

    /// Whether something is left of the context's budget, or it has
    /// time without an end.
    fn has_left(&self, s: Header) -> Result<bool, Fault> {
        Ok(s.has_time(&self.mem)? && !self.spent(s)?)
    }

    /// The count at which the period that runs ends, of a context of
    /// which nothing is left.
    fn period_end(&self, s: Header) -> Result<u64, Fault> {
        match self.period_of(s)? {
            Some((true, end)) => Ok(end),
            _ => Err(Fault::Corrupt(s.at())),
        }
    }

    /// A context that rests is on no timer: its budget is filled when
    /// it is asked for, if its period has ended by then.
    fn look_at(&mut self, s: Header) -> Result<bool, Fault> {
        if self.rests(s)? && self.spent(s)? {
            if let Some((true, end)) = self.period_of(s)? {
                if end <= self.now() && !self.filled(s)? {
                    self.emptied(s)?;
                }
            }
        }
        self.has_left(s)
    }

    /// The place goes from `from`, which rests from now on, to the
    /// other of its pair. The caller puts the thread that has it in
    /// the queue it belongs in.
    fn trade(&mut self, from: Header, to: Header) -> Result<(), Fault> {
        let ranked = self.ranked_by(from)?;
        let holder = from.sched(&self.mem, self.keys)?;
        let lent = from.lent(&self.mem, self.keys)?;
        let depth = from.lent_depth(&self.mem)?;
        self.timer_remove(from)?;
        let (mut at, mut renamed) = (lent, 0u64);
        for _ in 0..MAX_LEND_DEPTH {
            let Some(reply) = at else {
                break;
            };
            reply.set_lent(&mut self.mem, Some(to))?;
            at = reply.lent_outer(&self.mem, self.keys)?;
            renamed = renamed.saturating_add(1);
        }
        if at.is_some() || renamed != depth {
            return Err(Fault::Corrupt(from.at()));
        }
        if let Some(t) = holder {
            t.set_sched(&mut self.mem, Some(to))?;
        }
        to.set_sched(&mut self.mem, holder)?;
        to.set_lent(&mut self.mem, lent)?;
        to.set_lent_depth(&mut self.mem, depth)?;
        let owed = self.time_owes(from)?.max(self.time_owes(to)?);
        self.set_time_owes(to, owed)?;
        self.set_time_owes(from, 0)?;
        self.set_sched_flag(to, sched::RESTS, false)?;
        from.set_sched(&mut self.mem, None)?;
        from.set_lent(&mut self.mem, None)?;
        from.set_lent_depth(&mut self.mem, 0)?;
        self.set_sched_flag(from, sched::RESTS, true)?;
        match ranked {
            Some(t) => self.ranks(t),
            None => Ok(()),
        }
    }

    /// The thread is ready after a wait: if it has a pair, the first
    /// is current if there is time in it, else the second. The caller
    /// requeues the thread.
    pub(crate) fn first_again(&mut self, t: Header) -> Result<(), Fault> {
        let Some(current) = t.sched(&self.mem, self.keys)? else {
            return Ok(());
        };
        let Some(other) = current.second(&self.mem, self.keys)? else {
            return Ok(());
        };
        if !self.sched_flag(current, sched::FIRST)? && self.look_at(other)? {
            return self.trade(current, other);
        }
        self.go_on(current)
    }

    /// If nothing is left of the current one of a pair, the other
    /// takes its place where there is time in it; if not, whoever has
    /// the pair is held, and the one whose period ends first has the
    /// place, on the timer.
    pub(crate) fn go_on(&mut self, current: Header) -> Result<(), Fault> {
        let Some(other) = current.second(&self.mem, self.keys)? else {
            return Ok(());
        };
        if self.has_left(current)? {
            return Ok(());
        }
        if self.look_at(other)? {
            self.trade(current, other)?;
            return match other.sched(&self.mem, self.keys)? {
                Some(t) => self.requeue(t),
                None => Ok(()),
            };
        }
        let mut holder = current;
        if self.period_end(other)? < self.period_end(current)? {
            self.trade(current, other)?;
            holder = other;
        }
        if !self.sched_flag(holder, sched::TIMED)? {
            self.on_timer(holder)?;
        }
        match holder.sched(&self.mem, self.keys)? {
            Some(t) => {
                self.give_up(t)?;
                self.out_of_time(t)
            }
            None => Ok(()),
        }
    }

    /// The link of the pair `one` is in ends, if it is in one. The
    /// place is the first's again, and each is as any context: used
    /// up, it is on the timer until it is filled.
    pub(crate) fn cut(&mut self, one: Header) -> Result<(), Fault> {
        let Some(other) = one.second(&self.mem, self.keys)? else {
            return Ok(());
        };
        let (first, second) = if self.sched_flag(one, sched::FIRST)? {
            (one, other)
        } else {
            (other, one)
        };
        if self.rests(first)? {
            self.look_at(first)?;
            self.trade(second, first)?;
        } else {
            self.look_at(second)?;
        }
        self.set_sched_flag(first, sched::FIRST, false)?;
        for s in [first, second] {
            s.set_reserve(&mut self.mem, None)?;
            self.set_sched_flag(s, sched::RESTS, false)?;
            if s.has_time(&self.mem)? && self.spent(s)? && !self.sched_flag(s, sched::TIMED)? {
                self.on_timer(s)?;
            }
        }
        let Some(t) = first.sched(&self.mem, self.keys)? else {
            return Ok(());
        };
        if !self.has_left(first)? {
            self.give_up(t)?;
        }
        self.out_of_time(t)
    }

    /// Nobody has the pair any more: the link ends, so that whoever
    /// is given the first next does not run on this one's second.
    pub(crate) fn cut_if_free(&mut self, s: Header) -> Result<(), Fault> {
        if s.sched(&self.mem, self.keys)?.is_none()
            && s.lent(&self.mem, self.keys)?.is_none()
            && !self.rests(s)?
        {
            self.cut(s)?;
        }
        Ok(())
    }

    /// Before the SchedContext has other time. A pair with no time in
    /// one of the two is none; a first that nobody has is being
    /// handed on, and brings no second along (review finding
    /// C-SC-12); and while somebody has the pair both stay on their
    /// core.
    ///
    /// # Errors
    /// `AlreadyMapped` for another core in one of a pair that stays.
    pub(crate) fn pair_stays(
        &mut self,
        s: Header,
        time: bool,
        core: Option<u32>,
    ) -> Result<(), Stop> {
        if s.second(&self.mem, self.keys)?.is_none() {
            return Ok(());
        }
        let free = self.sched_flag(s, sched::FIRST)?
            && !self.rests(s)?
            && s.sched(&self.mem, self.keys)?.is_none()
            && s.lent(&self.mem, self.keys)?.is_none();
        if !time || free {
            return Ok(self.cut(s)?);
        }
        if core.is_some_and(|core| s.sched_core(&self.mem) != Ok(core)) {
            return Err(Error::AlreadyMapped.into());
        }
        Ok(())
    }
}
