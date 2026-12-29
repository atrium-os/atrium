//! Lending a SchedContext over a call (kernel spec §6.2; the rules
//! are the model's, `columen-model/src/lend.rs`).
//!
//! The SchedContext names the Reply object through which it reached
//! the thread that has it, and that Reply object names the one
//! before: a stack through the Reply objects that hold the callers,
//! at most [`MAX_LEND_DEPTH`] deep, so that whoever ends a call
//! anywhere along it does bounded work. A link is written at both
//! ends and read at both; a Reply object that goes lets its caller
//! go first, which takes it out of the stack, so no link outlives
//! what it names (review finding C-L-2).

use crate::handle::Header;
use crate::kernel::{Kernel, SlotName, Stop};
use crate::mem::{Fault, Mem};
use columen_abi::{Error, ObjectType};

/// The most passive servers one SchedContext is lent through at once.
pub const MAX_LEND_DEPTH: u64 = 8;

impl<M: Mem> Kernel<M> {
    /// Whether the call of `caller` may meet `receiver`: `TooDeep` if
    /// the meeting would lend the caller's SchedContext deeper than
    /// it goes.
    pub(crate) fn lend_fit(&self, caller: Header, receiver: Header) -> Result<(), Stop> {
        let has = receiver.sched(&self.mem, self.keys)?.is_some();
        if has && !self.on_reserve(receiver)? {
            return Ok(());
        }
        let Some(s) = caller.sched(&self.mem, self.keys)? else {
            return Ok(());
        };
        // A reserve is never lent: a caller that runs on its own
        // meets no receiver that has no time at all.
        if self.on_reserve(caller)? {
            return if has {
                Ok(())
            } else {
                Err(Error::NotConfigured.into())
            };
        }
        if s.lent_depth(&self.mem)? >= MAX_LEND_DEPTH {
            return Err(Error::TooDeep.into());
        }
        Ok(())
    }

    /// The call of `caller` has met `receiver`, and `reply` holds the
    /// caller: a receiver without a SchedContext has the caller's
    /// from now until that Reply object lets the caller go.
    pub(crate) fn lend(
        &mut self,
        caller: Header,
        receiver: Header,
        reply: Header,
    ) -> Result<(), Fault> {
        if self.level_of(caller)? > self.level_of(receiver)? {
            self.below = self.below.saturating_add(1);
        }
        let rests = self.on_reserve(receiver)?;
        if receiver.sched(&self.mem, self.keys)?.is_some() && !rests {
            return Ok(());
        }
        let Some(s) = caller.sched(&self.mem, self.keys)? else {
            return Ok(());
        };
        if self.on_reserve(caller)? {
            return Ok(());
        }
        // The receiver's reserve comes off first: the caller's time
        // takes over at once.
        self.reserve_rests(receiver)?;
        let depth = s.lent_depth(&self.mem)?;
        if depth >= MAX_LEND_DEPTH {
            return Err(Fault::Corrupt(s.at()));
        }
        let outer = s.lent(&self.mem, self.keys)?;
        // The caller's deadline stays on the timer of the core its
        // time was on.
        self.timer_stays(caller, s.sched_core(&self.mem)?)?;
        // What the time owes is owed at the caller's level, and waits
        // with the caller.
        let owed = self.time_owes(s)?;
        if owed != 0 {
            self.set_turns_lent(caller, owed)?;
            self.set_time_owes(s, 0)?;
        }
        caller.set_sched(&mut self.mem, None)?;
        receiver.set_sched(&mut self.mem, Some(s))?;
        s.set_sched(&mut self.mem, Some(receiver))?;
        reply.set_lent(&mut self.mem, Some(s))?;
        reply.set_lent_outer(&mut self.mem, outer)?;
        s.set_lent(&mut self.mem, Some(reply))?;
        s.set_lent_depth(&mut self.mem, depth.saturating_add(1))
    }

    /// How many calls and fault reports met a receiver of a lower
    /// level than their maker's. A lend changes no level, so while
    /// such a call lasts every thread of a level between the two goes
    /// before it (kernel spec §8.3): on a machine whose servers have
    /// the levels they need this is nought.
    #[must_use]
    pub const fn met_below(&self) -> u64 {
        self.below
    }

    /// The Reply object `reply` lets its caller go: a SchedContext
    /// lent through it is taken from whoever has it and bound to
    /// `caller`, if that thread can have it. Reply objects further
    /// along the chain forget it. Where the call was `cut`, by
    /// nobody's answer, each server that loses the time goes on for
    /// it on its reserve (kernel spec §6.2e).
    pub(crate) fn unlend(
        &mut self,
        reply: Header,
        caller: Option<Header>,
        cut: bool,
    ) -> Result<(), Fault> {
        let Some(s) = reply.lent(&self.mem, self.keys)? else {
            return Ok(());
        };
        let corrupt = Fault::Corrupt(s.at());
        let mut at = s.lent(&self.mem, self.keys)?;
        let mut depth = s.lent_depth(&self.mem)?;
        let mut found = false;
        // What this caller's level is owed goes with the time from here
        // on. If a server cut off here had some of its own to give up,
        // they are for the same budgets.
        if let Some(t) = caller {
            let owed = self.turns_lent(t)?;
            if owed != 0 {
                self.set_turns_lent(t, 0)?;
                let more = owed.max(self.time_owes(s)?);
                self.set_time_owes(s, more)?;
            }
        }
        for _ in 0..MAX_LEND_DEPTH {
            let Some(top) = at else {
                break;
            };
            if top.lent(&self.mem, self.keys)? != Some(s) {
                return Err(corrupt);
            }
            at = top.lent_outer(&self.mem, self.keys)?;
            if let Some(t) = top.held(&self.mem, self.keys)? {
                if self.turns_lent(t)? != 0 {
                    self.set_turns_lent(t, 0)?;
                }
                if cut && top != reply {
                    self.cut_off(t, s)?;
                }
            }
            top.set_lent(&mut self.mem, None)?;
            top.set_lent_outer(&mut self.mem, None)?;
            depth = depth.checked_sub(1).ok_or(corrupt)?;
            // The next one down is the top for the reads that follow.
            s.set_lent(&mut self.mem, at)?;
            if top == reply {
                found = true;
                break;
            }
        }
        if !found {
            return Err(corrupt);
        }
        s.set_lent_depth(&mut self.mem, depth)?;
        if let Some(holder) = s.sched(&self.mem, self.keys)? {
            // As for a thread whose SchedContext is unbound.
            self.give_up(holder)?;
            if cut {
                self.cut_off(holder, s)?;
            }
            self.timer_stays(holder, s.sched_core(&self.mem)?)?;
            holder.set_sched(&mut self.mem, None)?;
            s.set_sched(&mut self.mem, None)?;
            self.requeue(holder)?;
        }
        let Some(caller) = caller else {
            return self.cut_if_free(s);
        };
        if caller.kind(&self.mem)? == ObjectType::Thread
            && caller.caps(&self.mem)? != 0
            && !caller.is_dying(&self.mem)?
            && caller.sched(&self.mem, self.keys)?.is_none()
        {
            caller.set_sched(&mut self.mem, Some(s))?;
            s.set_sched(&mut self.mem, Some(caller))?;
        }
        self.cut_if_free(s)
    }

    /// Each thread that waits for an answer with this time, the one
    /// that lent it last first.
    pub(crate) fn each_lender(
        &mut self,
        s: Header,
        mut f: impl FnMut(&mut Self, Header) -> Result<(), Fault>,
    ) -> Result<(), Fault> {
        let mut at = s.lent(&self.mem, self.keys)?;
        for _ in 0..MAX_LEND_DEPTH {
            let Some(reply) = at else {
                break;
            };
            if let Some(caller) = reply.held(&self.mem, self.keys)? {
                f(self, caller)?;
            }
            at = reply.lent_outer(&self.mem, self.keys)?;
        }
        Ok(())
    }

    /// Whether the thread runs on its reserve.
    pub(crate) fn on_reserve(&self, t: Header) -> Result<bool, Fault> {
        let s = t.sched(&self.mem, self.keys)?;
        Ok(s.is_some() && s == t.reserve(&self.mem, self.keys)?)
    }

    /// A thread that has a reserve, no SchedContext and no wait is
    /// bound to its reserve: it has something to go on with and
    /// nobody who will lend it time (kernel spec §6.2b). Called by
    /// [`Kernel::requeue`], which every loss of time and every end
    /// of a wait comes to.
    pub(crate) fn reserve_fits(&mut self, t: Header) -> Result<(), Fault> {
        if t.caps(&self.mem)? == 0
            || t.is_dying(&self.mem)?
            || t.sched(&self.mem, self.keys)?.is_some()
            || t.wait(&self.mem, self.keys)?.is_some()
        {
            return Ok(());
        }
        let Some(r) = t.reserve(&self.mem, self.keys)? else {
            return Ok(());
        };
        if r.sched(&self.mem, self.keys)?.is_some() {
            return Err(Fault::Corrupt(r.at()));
        }
        t.set_sched(&mut self.mem, Some(r))?;
        r.set_sched(&mut self.mem, Some(t))
    }

    /// The thread's reserve comes off, if it runs on it: it comes to
    /// wait in a receive, or meets a caller whose time it is lent.
    pub(crate) fn reserve_rests(&mut self, t: Header) -> Result<(), Fault> {
        if !self.on_reserve(t)? {
            return Ok(());
        }
        let r = t
            .reserve(&self.mem, self.keys)?
            .ok_or(Fault::Corrupt(t.at()))?;
        self.timer_stays(t, r.sched_core(&self.mem)?)?;
        t.set_sched(&mut self.mem, None)?;
        r.set_sched(&mut self.mem, None)
    }

    /// The call that sets or clears a thread's reserve (kernel spec
    /// §6.2b). Needs the write right on both.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `AlreadyMapped` if the thread has a reserve, or the
    /// SchedContext is bound, lent or a reserve; `NotConfigured` for
    /// one that has no time; `NotMapped` when there is none to clear.
    pub fn set_reserve(&mut self, thread: SlotName, sched: Option<SlotName>) -> Result<(), Stop> {
        let t = self.written(thread, ObjectType::Thread)?.object;
        let has = t.reserve(&self.mem, self.keys)?;
        let Some(sched) = sched else {
            return self.clear_reserve(t);
        };
        let s = self.written(sched, ObjectType::SchedContext)?.object;
        if has.is_some()
            || s.sched(&self.mem, self.keys)?.is_some()
            || s.lent(&self.mem, self.keys)?.is_some()
            || s.reserve(&self.mem, self.keys)?.is_some()
            || s.second(&self.mem, self.keys)?.is_some()
        {
            return Err(Error::AlreadyMapped.into());
        }
        // A reserve without time would leave its thread where it is
        // for good, with the caller it holds (review finding C-L-16).
        if !s.has_time(&self.mem)? {
            return Err(Error::NotConfigured.into());
        }
        t.set_reserve(&mut self.mem, Some(s))?;
        s.set_reserve(&mut self.mem, Some(t))?;
        if self.ranked_by(s)? == Some(t) {
            self.ranks(t)?;
        }
        self.requeue(t)?;
        Ok(())
    }

    /// The thread has a reserve no longer; if it runs on it, it has
    /// no time (and gives up its revoke, as at an unbinding).
    pub(crate) fn clear_reserve(&mut self, t: Header) -> Result<(), Stop> {
        let r = t
            .reserve(&self.mem, self.keys)?
            .ok_or(Stop::Refused(Error::NotMapped))?;
        let ranked = self.ranked_by(r)?.is_some();
        if self.on_reserve(t)? {
            self.give_up(t)?;
            self.reserve_rests(t)?;
        }
        r.set_reserve(&mut self.mem, None)?;
        t.set_reserve(&mut self.mem, None)?;
        self.set_cut_for(t, None)?;
        if ranked {
            self.ranks(t)?;
        }
        self.requeue(t)?;
        Ok(())
    }

    /// The thread's reserve, or the thread a SchedContext is the
    /// reserve of. For checkers.
    ///
    /// # Errors
    /// As [`Header::reserve`].
    pub fn reserve_of(&self, h: Header) -> Result<Option<Header>, Fault> {
        h.reserve(&self.mem, self.keys)
    }

    /// A lent SchedContext is called back: the call of the thread it
    /// was first lent by ends with `Cancelled`, which returns it.
    pub(crate) fn recall(&mut self, s: Header) -> Result<(), Fault> {
        let Some(owner) = self.first_lender(s)? else {
            return Ok(());
        };
        self.cancel_wait(owner, Error::Cancelled)?;
        if s.lent(&self.mem, self.keys)?.is_some() {
            return Err(Fault::Corrupt(s.at()));
        }
        Ok(())
    }

    /// The thread the SchedContext was first lent by, if it is lent.
    pub(crate) fn first_lender(&self, s: Header) -> Result<Option<Header>, Fault> {
        let mut at = s.lent(&self.mem, self.keys)?;
        let mut first = None;
        for _ in 0..MAX_LEND_DEPTH {
            let Some(reply) = at else {
                break;
            };
            first = Some(reply);
            at = reply.lent_outer(&self.mem, self.keys)?;
        }
        let Some(first) = first else {
            return Ok(None);
        };
        first
            .held(&self.mem, self.keys)?
            .map(Some)
            .ok_or(Fault::Corrupt(first.at()))
    }

    /// The time of a lent SchedContext is on `core` from now on: the
    /// deadlines of the callers it is lent by are kept there. So the
    /// timer that ends such a call fires on the one core that can be
    /// running the thread the time is taken from, and that core
    /// stops it itself (review finding C-L-1).
    pub(crate) fn lenders_follow(&mut self, s: Header, core: u32) -> Result<(), Fault> {
        let mut at = s.lent(&self.mem, self.keys)?;
        for _ in 0..MAX_LEND_DEPTH {
            let Some(reply) = at else {
                break;
            };
            let caller = reply
                .held(&self.mem, self.keys)?
                .ok_or(Fault::Corrupt(reply.at()))?;
            self.timer_stays(caller, core)?;
            self.timer_follows(caller)?;
            at = reply.lent_outer(&self.mem, self.keys)?;
        }
        Ok(())
    }

    /// Whether the thread waits for the answer to a call that lent
    /// its SchedContext: it is bound to no other meanwhile, so that
    /// its deadline stays where the lent time is.
    pub(crate) fn has_lent(&self, t: Header) -> Result<bool, Fault> {
        Ok(match t.wait(&self.mem, self.keys)? {
            Some(crate::object::Waiting::Answering(reply)) => {
                reply.lent(&self.mem, self.keys)?.is_some()
            }
            _ => false,
        })
    }

    /// The SchedContext the thread is bound to, its own or one lent
    /// to it; or the thread a SchedContext is bound to. For checkers.
    ///
    /// # Errors
    /// As [`Header::sched`].
    pub fn sched_of(&self, h: Header) -> Result<Option<Header>, Fault> {
        h.sched(&self.mem, self.keys)
    }

    /// How deep the SchedContext is lent, and the Reply object through
    /// which it reached the thread that has it. For checkers.
    ///
    /// # Errors
    /// As [`Header::lent`].
    pub fn lent_of(&self, s: Header) -> Result<Option<(u64, Header)>, Fault> {
        let depth = s.lent_depth(&self.mem)?;
        Ok(s.lent(&self.mem, self.keys)?.map(|reply| (depth, reply)))
    }

    /// The SchedContext lent through the Reply object. For checkers.
    ///
    /// # Errors
    /// As [`Header::lent`].
    pub fn lent_through(&self, reply: Header) -> Result<Option<Header>, Fault> {
        reply.lent(&self.mem, self.keys)
    }
}
