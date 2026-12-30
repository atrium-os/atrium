//! Lending a SchedContext over a call (kernel spec §6.2).
//!
//! A server thread with no SchedContext of its own is *passive*: it
//! runs on the time of whoever calls it.
//!
//! - **A meeting lends.** Where a call, or a fault's report, meets a
//!   receiver that has no SchedContext and the caller has one, the
//!   SchedContext is bound to the receiver. A receiver with its own
//!   keeps to it and nothing moves. A message sent without a call
//!   lends nothing.
//! - **The Reply object remembers.** The SchedContext names the Reply
//!   object through which it reached the thread that has it, and that
//!   Reply object names the one before: a chain of passive servers is
//!   a stack threaded through the Reply objects that hold their
//!   callers, at most [`MAX_LEND_DEPTH`] deep. A call that would lend
//!   deeper is the caller's error, `TooDeep`.
//! - **It goes back when the Reply object lets its caller go**, however
//!   that comes about: an answer, the caller's deadline, a suspension,
//!   the Reply object or the endpoint going. The SchedContext is taken
//!   from whichever thread has it, in that step, and bound to that
//!   caller. If servers further along the chain had it, their Reply
//!   objects forget it in the same step: the depth bounds that work.
//!   Those servers stop until they are given time.
//! - **A caller that cannot take it back** (it is gone, or was given
//!   another meanwhile) leaves the SchedContext bound to no thread,
//!   with whatever time it has left; whoever holds its capability
//!   with the write right may bind it again once no Reply object
//!   names it.
//! - **Unbinding or destroying a lent SchedContext** ends the call of
//!   the thread it was first lent by, which brings it back, and then
//!   takes it from that thread: nobody keeps another's time by having
//!   been called.
//! - Names are kept with birth stamps, as everywhere: a Reply object
//!   made later in the same place is not the one the SchedContext
//!   named (review finding C-L-2).

use crate::state::{Error, Kind, ObjId, SlotRef, State};

/// The most passive servers one SchedContext is lent through at once.
pub const MAX_LEND_DEPTH: u8 = 8;

/// The same as a number of places.
const LENDERS: usize = 8;
const _: () = assert!(MAX_LEND_DEPTH == 8 && LENDERS == 8);

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// Whether the call of `caller` may meet `receiver`: `TooDeep` if
    /// the meeting would lend the caller's SchedContext deeper than
    /// it goes.
    pub(crate) fn lend_fit(&self, caller: ObjId, receiver: ObjId) -> Result<(), Error> {
        let to = self.obj(receiver)?;
        if to.sched.is_some() && !self.on_reserve(receiver)? {
            return Ok(());
        }
        let Some((sched, _)) = self.obj(caller)?.sched else {
            return Ok(());
        };
        // A reserve is never lent: a caller that runs on its own
        // meets no receiver that has no time at all.
        if self.on_reserve(caller)? {
            return match to.sched {
                Some(_) => Ok(()),
                None => Err(Error::NotConfigured),
            };
        }
        if self.obj(sched)?.depth >= MAX_LEND_DEPTH {
            return Err(Error::TooDeep);
        }
        Ok(())
    }

    /// The call of `caller` has met `receiver`, and `reply` holds the
    /// caller: a receiver without a SchedContext has the caller's
    /// from now until that Reply object lets the caller go.
    pub(crate) fn lend(
        &mut self,
        caller: ObjId,
        receiver: ObjId,
        reply: (ObjId, u64),
    ) -> Result<(), Error> {
        let to = *self.obj(receiver)?;
        let rests = self.on_reserve(receiver)?;
        if to.sched.is_some() && !rests {
            return Ok(());
        }
        let Some((sched, born)) = self.obj(caller)?.sched else {
            return Ok(());
        };
        if self.on_reserve(caller)? {
            return Ok(());
        }
        // The receiver's reserve comes off first: the caller's time
        // takes over at once.
        if rests {
            self.reserve_rests(receiver)?;
        }
        let s = *self.obj(sched)?;
        let depth = s
            .depth
            .checked_add(1)
            .filter(|d| *d <= MAX_LEND_DEPTH)
            .ok_or(Error::Internal)?;
        // The caller's deadline stays on the timer of the core its
        // time was on.
        let c = self.obj_mut(caller)?;
        c.sched = None;
        c.timed = s.core;
        // What the time owes is owed at the caller's level.
        c.turns_owed = s.turns_owed;
        self.obj_mut(receiver)?.sched = Some((sched, born));
        let o = self.obj_mut(sched)?;
        o.sched = Some((receiver, to.born));
        o.lent = Some(reply);
        o.turns_owed = 0;
        o.depth = depth;
        let r = self.obj_mut(reply.0)?;
        r.lent = Some((sched, born));
        r.outer = s.lent;
        Ok(())
    }

    /// The Reply object `reply` lets its caller go: a SchedContext
    /// lent through it is taken from whoever has it and bound to
    /// `caller`, if that thread can have it. Reply objects further
    /// along the chain forget it.
    ///
    /// Where the call was `cut`, by nobody's answer, each server that
    /// loses the time goes on for it on its reserve (kernel spec
    /// §6.2e).
    pub(crate) fn unlend(
        &mut self,
        reply: ObjId,
        caller: Option<ObjId>,
        cut: bool,
    ) -> Result<(), Error> {
        let r = *self.obj(reply)?;
        let Some((sched, born)) = r.lent else {
            return Ok(());
        };
        let s = *self.obj(sched)?;
        if s.kind != Some(Kind::SchedContext) || s.born != born {
            return Err(Error::Internal);
        }
        let (mut at, mut depth, mut found) = (s.lent, s.depth, false);
        // What this caller's level is owed goes with the time from here
        // on; the servers cut off had theirs for the same budgets.
        let mut owed = s.turns_owed;
        if let Some(caller) = caller {
            let lent = core::mem::take(&mut self.obj_mut(caller)?.turns_owed);
            owed = owed.max(lent);
        }
        for _ in 0..MAX_LEND_DEPTH {
            let Some((top, stamp)) = at else {
                break;
            };
            let t = *self.obj(top)?;
            if t.kind != Some(Kind::Reply) || t.born != stamp || t.lent != Some((sched, born)) {
                return Err(Error::Internal);
            }
            if let Some((held, _)) = t.holds {
                self.obj_mut(held)?.turns_owed = 0;
                if cut && top != reply {
                    self.cut_off(held, sched)?;
                }
            }
            let x = self.obj_mut(top)?;
            x.lent = None;
            x.outer = None;
            depth = depth.checked_sub(1).ok_or(Error::Internal)?;
            at = t.outer;
            if top == reply {
                found = true;
                break;
            }
        }
        if !found {
            return Err(Error::Internal);
        }
        if let Some((holder, _)) = s.sched {
            // As for a thread whose SchedContext is unbound.
            self.give_up(holder)?;
            if cut {
                self.cut_off(holder, sched)?;
            }
            let h = self.obj_mut(holder)?;
            h.sched = None;
            h.timed = s.core;
        }
        let o = self.obj_mut(sched)?;
        o.sched = None;
        o.lent = at;
        o.depth = depth;
        o.turns_owed = owed;
        // A holder left with work and no time goes on on its
        // reserve, if it has one.
        if let Some((holder, _)) = s.sched {
            self.reserve_fits(holder)?;
        }
        let Some(caller) = caller else {
            return self.cut_if_free(sched);
        };
        let c = *self.obj(caller)?;
        if c.kind == Some(Kind::Thread) && c.caps != 0 && !c.dying && c.sched.is_none() {
            self.obj_mut(caller)?.sched = Some((sched, born));
            self.obj_mut(sched)?.sched = Some((caller, c.born));
        }
        self.cut_if_free(sched)
    }

    /// Whether the thread runs on its reserve.
    pub(crate) fn on_reserve(&self, thread: ObjId) -> Result<bool, Error> {
        let t = self.obj(thread)?;
        Ok(match (t.sched, t.reserve) {
            (Some((s, _)), Some((r, _))) => s == r,
            _ => false,
        })
    }

    /// A thread that has a reserve, no SchedContext and no wait is
    /// bound to its reserve: it has something to go on with and
    /// nobody who will lend it time (kernel spec §6.2b). Called
    /// wherever a thread loses its time or a wait of its ends.
    pub(crate) fn reserve_fits(&mut self, thread: ObjId) -> Result<(), Error> {
        let t = *self.obj(thread)?;
        if t.kind != Some(Kind::Thread)
            || t.caps == 0
            || t.dying
            || t.sched.is_some()
            || t.wait.is_some()
        {
            return Ok(());
        }
        let Some((reserve, born)) = t.reserve else {
            return Ok(());
        };
        let r = self.obj_mut(reserve)?;
        if r.kind != Some(Kind::SchedContext) || r.born != born || r.sched.is_some() {
            return Err(Error::Internal);
        }
        r.sched = Some((thread, t.born));
        self.obj_mut(thread)?.sched = Some((reserve, born));
        self.stamp_woken(thread)
    }

    /// The thread's reserve comes off, if it runs on it: it comes to
    /// wait in a receive, or meets a caller whose time it is lent.
    pub(crate) fn reserve_rests(&mut self, thread: ObjId) -> Result<(), Error> {
        if !self.on_reserve(thread)? {
            return Ok(());
        }
        let (reserve, _) = self.obj(thread)?.reserve.ok_or(Error::Internal)?;
        let core = self.obj(reserve)?.core;
        self.obj_mut(reserve)?.sched = None;
        let t = self.obj_mut(thread)?;
        t.sched = None;
        t.timed = core;
        Ok(())
    }

    /// The call that sets or clears a thread's reserve. Needs WRITE
    /// on both. A SchedContext that is a reserve is bound by no call
    /// and never lent, and is one thread's only. Clearing it takes
    /// it from the thread if the thread runs on it.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `AlreadyMapped` if the thread has a reserve, or the
    /// SchedContext is bound, lent or a reserve; `NotConfigured` for
    /// one that has no time; `NotMapped` when there is none to clear.
    pub fn set_reserve(&mut self, thread: SlotRef, sched: Option<SlotRef>) -> Result<(), Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        let t = *self.obj(tcap.obj)?;
        let Some(sched) = sched else {
            return self.clear_reserve(tcap.obj);
        };
        let scap = self.written(sched, Kind::SchedContext)?;
        let s = *self.obj(scap.obj)?;
        if t.reserve.is_some()
            || s.sched.is_some()
            || s.lent.is_some()
            || s.reserve.is_some()
            || s.second.is_some()
        {
            return Err(Error::AlreadyMapped);
        }
        // A reserve without time would leave its thread where it is
        // for good, with the caller it holds (review finding C-L-16).
        if !s.budget {
            return Err(Error::NotConfigured);
        }
        self.obj_mut(tcap.obj)?.reserve = Some((scap.obj, s.born));
        self.obj_mut(scap.obj)?.reserve = Some((tcap.obj, t.born));
        if self.ranked_by(scap.obj)? == Some(tcap.obj) {
            self.ranks(tcap.obj)?;
        }
        self.reserve_fits(tcap.obj)
    }

    /// The thread has a reserve no longer; if it runs on it, it has
    /// no time (and gives up its revoke, as at an unbinding).
    pub(crate) fn clear_reserve(&mut self, thread: ObjId) -> Result<(), Error> {
        let (reserve, _) = self.obj(thread)?.reserve.ok_or(Error::NotMapped)?;
        let ranked = self.ranked_by(reserve)?.is_some();
        if self.on_reserve(thread)? {
            self.give_up(thread)?;
            self.reserve_rests(thread)?;
        }
        self.obj_mut(reserve)?.reserve = None;
        let t = self.obj_mut(thread)?;
        t.reserve = None;
        t.cut_for = None;
        if ranked {
            self.ranks(thread)?;
        }
        Ok(())
    }

    /// The thread's reserve, for checkers.
    #[must_use]
    pub fn reserve_of(&self, thread: ObjId) -> Option<ObjId> {
        let t = self.objs.get(usize::from(thread.0))?;
        (t.kind == Some(Kind::Thread))
            .then_some(t.reserve)?
            .map(|(r, _)| r)
    }

    /// A lent SchedContext is called back: the call of the thread it
    /// was first lent by ends with `Cancelled`, which returns it.
    pub(crate) fn recall(&mut self, sched: ObjId) -> Result<(), Error> {
        let Some(owner) = self.first_lender(sched)? else {
            return Ok(());
        };
        self.cancel_wait(owner, Error::Cancelled)?;
        if self.obj(sched)?.lent.is_some() {
            return Err(Error::Internal);
        }
        Ok(())
    }

    /// The caller whose time the SchedContext is while it is lent. For
    /// checkers.
    #[must_use]
    pub fn first_lender_of(&self, sched: ObjId) -> Option<ObjId> {
        self.first_lender(sched).ok().flatten()
    }

    /// The thread the SchedContext was first lent by, if it is lent.
    pub(crate) fn first_lender(&self, sched: ObjId) -> Result<Option<ObjId>, Error> {
        let mut at = self.obj(sched)?.lent;
        let mut first = None;
        for _ in 0..MAX_LEND_DEPTH {
            let Some((reply, _)) = at else {
                break;
            };
            first = Some(reply);
            at = self.obj(reply)?.outer;
        }
        let Some(first) = first else {
            return Ok(None);
        };
        let (owner, _) = self.obj(first)?.holds.ok_or(Error::Internal)?;
        Ok(Some(owner))
    }

    /// The threads that wait for an answer with this time, the one that
    /// lent it last first.
    pub(crate) fn lenders(&self, sched: ObjId) -> Result<[Option<ObjId>; LENDERS], Error> {
        let mut found = [None; LENDERS];
        let mut at = self.obj(sched)?.lent;
        for place in &mut found {
            let Some((reply, _)) = at else {
                break;
            };
            let r = *self.obj(reply)?;
            *place = Some(r.holds.ok_or(Error::Internal)?.0);
            at = r.outer;
        }
        Ok(found)
    }

    /// The time of a lent SchedContext is on `core` from now on: the
    /// deadlines of the callers it is lent by are kept there. So the
    /// timer that ends such a call fires on the one core that can be
    /// running the thread the time is taken from, and that core
    /// stops it itself (review finding C-L-1).
    pub(crate) fn lenders_follow(&mut self, sched: ObjId, core: u8) -> Result<(), Error> {
        let mut at = self.obj(sched)?.lent;
        for _ in 0..MAX_LEND_DEPTH {
            let Some((reply, _)) = at else {
                break;
            };
            let r = *self.obj(reply)?;
            let (caller, _) = r.holds.ok_or(Error::Internal)?;
            self.obj_mut(caller)?.timed = core;
            at = r.outer;
        }
        Ok(())
    }

    /// Whether a caller that lent this time, at any depth, has its
    /// deadline kept on another core than `core`. For checkers.
    #[must_use]
    pub fn lender_elsewhere(&self, sched: ObjId, core: u8) -> bool {
        let mut at = self.objs.get(usize::from(sched.0)).and_then(|s| s.lent);
        for _ in 0..MAX_LEND_DEPTH {
            let Some((reply, _)) = at else {
                return false;
            };
            let Some(r) = self.objs.get(usize::from(reply.0)) else {
                return true;
            };
            let Some((caller, _)) = r.holds else {
                return true;
            };
            if self.timer_core(caller) != Some(core) {
                return true;
            }
            at = r.outer;
        }
        false
    }

    /// Whether the thread waits for the answer to a call that lent
    /// its SchedContext: it is bound to no other meanwhile, so that
    /// its deadline stays where the lent time is.
    pub(crate) fn has_lent(&self, thread: ObjId) -> Result<bool, Error> {
        Ok(match self.obj(thread)?.wait {
            Some(crate::wait::Wait::Answering { reply, .. }) => self.obj(reply.0)?.lent.is_some(),
            _ => false,
        })
    }

    /// How deep the SchedContext is lent, and the Reply object through
    /// which it reached the thread that has it. For checkers.
    #[must_use]
    pub fn lent_of(&self, sched: ObjId) -> Option<(u8, ObjId)> {
        let s = self.objs.get(usize::from(sched.0))?;
        if s.kind != Some(Kind::SchedContext) {
            return None;
        }
        s.lent.map(|(reply, _)| (s.depth, reply))
    }

    /// The SchedContext lent through the Reply object, and the Reply
    /// object that SchedContext named before. For checkers.
    #[must_use]
    pub fn lent_through(&self, reply: ObjId) -> Option<(ObjId, Option<ObjId>)> {
        let r = self.objs.get(usize::from(reply.0))?;
        if r.kind != Some(Kind::Reply) {
            return None;
        }
        r.lent
            .map(|(sched, _)| (sched, r.outer.map(|(outer, _)| outer)))
    }
}
