//! A second SchedContext (kernel spec §8.4).
//!
//! A SchedContext, the first, may name another, the second: whoever
//! has the first goes on on the second when the first is used up.
//!
//! - **The two are one pair, and one of them is current.** What a
//!   thread is bound to, what is lent and given back, is the current
//!   one: it has the pair's *place*. The other rests: it is bound to
//!   nobody, lent by nobody, and on no timer.
//! - **A change of the current one moves the place**
//!   ([`State::trade`]): the thread that has the pair and the Reply
//!   objects it is lent through name the other from then on. Nothing
//!   else in the model asks whether a context has a second.
//! - **When it changes** is settled at three moments only: whoever has
//!   the pair is ready after a wait ([`State::first_again`]), the current
//!   one is used up, or neither had time and one is filled
//!   ([`State::go_on`]).
//! - **The link ends** by the call that made it, when either context
//!   goes or is given no time, when the pair is taken from its last
//!   holder, and when a first that nobody has is configured anew
//!   (review finding C-SC-12): a context that is handed on brings
//!   nobody's second along.

use crate::state::{Error, Kind, ObjId, SlotRef, State};

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// `SchedControl.SetSecond`: `first` names `second` from now on,
    /// or none. Needs WRITE on the control and on the contexts. That
    /// there is no link to end is no error.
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
        control: SlotRef,
        first: SlotRef,
        second: Option<SlotRef>,
    ) -> Result<(), Error> {
        self.written(control, Kind::SchedControl)?;
        let first = self.written(first, Kind::SchedContext)?.obj;
        let f = *self.obj(first)?;
        let Some(second) = second else {
            return match f.second {
                Some(_) if !f.is_first => Err(Error::BadArgument),
                Some(_) => self.cut(first),
                None => Ok(()),
            };
        };
        let second = self.written(second, Kind::SchedContext)?.obj;
        let s = *self.obj(second)?;
        if first == second || f.core != s.core {
            return Err(Error::BadArgument);
        }
        if f.second.is_some()
            || s.second.is_some()
            || f.reserve.is_some()
            || s.reserve.is_some()
            || s.sched.is_some()
            || s.lent.is_some()
        {
            return Err(Error::AlreadyMapped);
        }
        if !f.budget || !s.budget {
            return Err(Error::NotConfigured);
        }
        let o = self.obj_mut(first)?;
        o.second = Some((second, s.born));
        o.is_first = true;
        let o = self.obj_mut(second)?;
        o.second = Some((first, f.born));
        // A pair is one maker's time.
        o.number = f.number;
        o.rests = true;
        o.until = None;
        self.go_on(first)
    }

    /// The other of the pair the context is in, if it is in one.
    pub(crate) fn other_of(&self, sched: ObjId) -> Result<Option<ObjId>, Error> {
        Ok(self.obj(sched)?.second.map(|(other, _)| other))
    }

    /// Whether something is left of the context's budget, or it has
    /// time without an end.
    fn has_left(&self, sched: ObjId) -> Result<bool, Error> {
        let s = self.obj(sched)?;
        Ok(s.budget && (s.slice.is_none() || s.left != 0))
    }

    /// A context that rests is on no timer: its budget is filled when
    /// it is asked for, if its period has ended by then.
    fn look_at(&mut self, sched: ObjId) -> Result<bool, Error> {
        let s = self.obj(sched)?;
        let ended = s.period.is_some_and(|end| end <= self.now());
        if s.rests && s.slice.is_some() && s.left == 0 && ended {
            self.fill(sched)?;
        }
        self.has_left(sched)
    }

    /// The place goes from `from`, which rests from now on, to the
    /// other of its pair.
    fn trade(&mut self, from: ObjId, to: ObjId) -> Result<(), Error> {
        let (f, born) = (*self.obj(from)?, self.obj(to)?.born);
        let ranked = self.ranked_by(from)?;
        let mut at = f.lent;
        for _ in 0..crate::MAX_LEND_DEPTH {
            let Some((reply, _)) = at else { break };
            let r = self.obj_mut(reply)?;
            r.lent = Some((to, born));
            at = r.outer;
        }
        if let Some((holder, _)) = f.sched {
            self.obj_mut(holder)?.sched = Some((to, born));
        }
        let o = self.obj_mut(to)?;
        o.sched = f.sched;
        o.lent = f.lent;
        o.depth = f.depth;
        o.rests = false;
        o.turns_owed = o.turns_owed.max(f.turns_owed);
        let o = self.obj_mut(from)?;
        o.turns_owed = 0;
        o.sched = None;
        o.lent = None;
        o.depth = 0;
        o.rests = true;
        o.until = None;
        match ranked {
            Some(t) => self.ranks(t),
            None => Ok(()),
        }
    }

    /// The thread is ready after a wait: if it has a pair, the first
    /// is current if there is time in it, else the second.
    pub(crate) fn first_again(&mut self, thread: ObjId) -> Result<(), Error> {
        let t = self.obj(thread)?;
        let Some((current, _)) = t.sched.filter(|_| t.kind == Some(Kind::Thread)) else {
            return Ok(());
        };
        let Some(other) = self.other_of(current)? else {
            return Ok(());
        };
        if !self.obj(current)?.is_first && self.look_at(other)? {
            return self.trade(current, other);
        }
        self.go_on(current)
    }

    /// If nothing is left of the current one of a pair, the other
    /// takes its place where there is time in it; if not, whoever has
    /// the pair is held, and the one whose period ends first has the
    /// place, on the timer.
    pub(crate) fn go_on(&mut self, current: ObjId) -> Result<(), Error> {
        let Some(other) = self.other_of(current)? else {
            return Ok(());
        };
        if self.has_left(current)? {
            return Ok(());
        }
        if self.look_at(other)? {
            self.trade(current, other)?;
            return match self.obj(other)?.sched {
                Some((t, _)) => self.woke(t),
                None => Ok(()),
            };
        }
        let end = |s: &Self, id: ObjId| s.obj(id).map(|o| o.period);
        let (Some(here), Some(there)) = (end(self, current)?, end(self, other)?) else {
            return Err(Error::Internal);
        };
        let holder = if there < here {
            self.trade(current, other)?;
            other
        } else {
            current
        };
        self.on_timer(holder)?;
        match self.obj(holder)?.sched {
            Some((t, _)) => self.give_up(t),
            None => Ok(()),
        }
    }

    /// A context of which nothing is left is on its core's timer until
    /// its period ends.
    fn on_timer(&mut self, sched: ObjId) -> Result<(), Error> {
        let s = self.obj(sched)?;
        let end = s.period.ok_or(Error::Internal)?;
        if s.until.is_none() {
            let number = self.timed_waits;
            self.timed_waits = number.checked_add(1).ok_or(Error::Internal)?;
            self.obj_mut(sched)?.until = Some((end, number));
        }
        Ok(())
    }

    /// The link of the pair `one` is in ends, if it is in one. The
    /// place is the first's again, and each is as any context: used
    /// up, it is on the timer until it is filled.
    pub(crate) fn cut(&mut self, one: ObjId) -> Result<(), Error> {
        let Some(other) = self.other_of(one)? else {
            return Ok(());
        };
        let (first, second) = if self.obj(one)?.is_first {
            (one, other)
        } else {
            (other, one)
        };
        if self.obj(first)?.rests {
            self.look_at(first)?;
            self.trade(second, first)?;
            if let (true, Some((t, _))) = (self.has_left(first)?, self.obj(first)?.sched) {
                self.woke(t)?;
            }
        } else {
            self.look_at(second)?;
        }
        for id in [first, second] {
            let o = self.obj_mut(id)?;
            o.second = None;
            o.is_first = false;
            o.rests = false;
            let used_up = o.budget && o.slice.is_some() && o.left == 0;
            if !used_up {
                continue;
            }
            self.on_timer(id)?;
            if let Some((t, _)) = self.obj(id)?.sched {
                if !self.has_left(id)? {
                    self.give_up(t)?;
                }
            }
        }
        Ok(())
    }

    /// Nobody has the pair any more: the link ends, so that whoever
    /// is given the first next does not run on this one's second.
    pub(crate) fn cut_if_free(&mut self, one: ObjId) -> Result<(), Error> {
        let o = *self.obj(one)?;
        if o.second.is_some() && !o.rests && o.sched.is_none() && o.lent.is_none() {
            self.cut(one)?;
        }
        Ok(())
    }

    /// The other of the pair the SchedContext is in, whether this one
    /// is the first, and whether it is the current one. For checkers.
    #[must_use]
    pub fn second_of(&self, sched: ObjId) -> Option<(ObjId, bool, bool)> {
        let s = self.objs.get(usize::from(sched.0))?;
        (s.kind == Some(Kind::SchedContext))
            .then_some(s.second)?
            .map(|(other, _)| (other, s.is_first, !s.rests))
    }

    /// The core the SchedContext is for. For checkers.
    #[must_use]
    pub fn sched_core(&self, sched: ObjId) -> Option<u8> {
        let s = self.objs.get(usize::from(sched.0))?;
        (s.kind == Some(Kind::SchedContext)).then_some(s.core)
    }
}
