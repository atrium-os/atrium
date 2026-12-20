//! Threads and the right to run (kernel spec §3.2, §3.3, §6.2).
//!
//! Only what the capability space needs to know of a thread:
//!
//! - **Whether it can run.** A thread is made stopped. It runs once it
//!   has been resumed and has a SchedContext with time in it. Time is
//!   not made from memory: `retype` makes a SchedContext empty, and only
//!   the holder of the `SchedControl`, a control object made at boot,
//!   puts time in one. Otherwise every cell that holds memory could take
//!   the processor from every other (the question of review findings
//!   C4-1 and C14-1, asked of processor time).
//! - **Where it runs.** A thread names its address space by object and
//!   birth stamp. It holds no capability to it and does not keep it
//!   alive: when the last capability to the space goes, the space goes,
//!   whoever revoked it, and the thread is not visited. Its link then
//!   leads nowhere and it stops at its next step ([`State::fault`]). What
//!   keeps the root table from being reused under a core that still has
//!   it loaded is the record of the space's destruction (the joined
//!   model), not the thread.
//! - **Its revoke.** A revoke in progress belongs to the thread that
//!   began it, and a thread has at most one. It is given up when the
//!   thread can no longer be relied on to finish it: suspended,
//!   destroyed, its SchedContext unbound, emptied or destroyed, or when
//!   it begins a revoke elsewhere. What it removed stays removed (review
//!   finding C3-2). A thread that is only preempted keeps its revoke.
//!
//! A thread and its SchedContext name each other, and both ends are
//! cleared in the same step, whichever goes first: one hop, so bounded.
//! The address space is the lazy link, because many threads share one.

use crate::state::{Cap, Error, Kind, ObjId, Progress, Rights, SlotRef, State};

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// The capability in `slot`, which must be of `kind` and carry WRITE.
    fn written(&self, slot: SlotRef, kind: Kind) -> Result<Cap, Error> {
        let cap = self.cap(slot)?.ok_or(Error::EmptySlot)?;
        if cap.kind != kind {
            return Err(Error::WrongKind);
        }
        if !cap.rights.contains(Rights::WRITE) {
            return Err(Error::NoRights);
        }
        Ok(cap)
    }

    /// Give up the thread's revoke in progress, if it has one.
    fn give_up(&mut self, thread: ObjId) -> Result<(), Error> {
        match self.obj(thread)?.revoking {
            Some(slot) => self.end_revoke(slot),
            None => Ok(()),
        }
    }

    /// The last capability to a thread or a SchedContext is gone: the two
    /// let go of each other, and the thread's revoke is given up.
    pub(crate) fn detach_thread(&mut self, id: ObjId) -> Result<(), Error> {
        let o = *self.obj(id)?;
        let thread = match o.kind {
            Some(Kind::Thread) => Some(id),
            Some(Kind::SchedContext) => o.sched.map(|(t, _)| t),
            _ => return Err(Error::Internal),
        };
        if let Some(t) = thread {
            self.give_up(t)?;
        }
        if let Some((other, _)) = o.sched {
            self.obj_mut(other)?.sched = None;
            self.obj_mut(id)?.sched = None;
        }
        Ok(())
    }

    /// `Thread.SetSpace`: the thread runs in this address space from now
    /// on. Needs WRITE on both. Replaces any earlier choice.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind` (also for a DMA domain),
    /// `NoRights`.
    pub fn set_space(&mut self, thread: SlotRef, space: SlotRef) -> Result<(), Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        let scap = self.written(space, Kind::AddressSpace)?;
        let born = self.obj(scap.obj)?.born;
        self.obj_mut(tcap.obj)?.space = Some((scap.obj, born));
        Ok(())
    }

    /// `Thread.BindSchedContext`. Needs WRITE on both; each is bound to
    /// at most one of the other.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`,
    /// `AlreadyMapped` if either is bound.
    pub fn bind_sched(&mut self, thread: SlotRef, sched: SlotRef) -> Result<(), Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        let scap = self.written(sched, Kind::SchedContext)?;
        let (t, s) = (*self.obj(tcap.obj)?, *self.obj(scap.obj)?);
        if t.sched.is_some() || s.sched.is_some() {
            return Err(Error::AlreadyMapped);
        }
        self.obj_mut(tcap.obj)?.sched = Some((scap.obj, s.born));
        self.obj_mut(scap.obj)?.sched = Some((tcap.obj, t.born));
        Ok(())
    }

    /// `SchedContext.Unbind`: take it from its thread, which stops running
    /// and gives up its revoke. Needs WRITE.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`, `NotMapped`
    /// if it is bound to no thread.
    pub fn unbind_sched(&mut self, sched: SlotRef) -> Result<(), Error> {
        let scap = self.written(sched, Kind::SchedContext)?;
        if self.obj(scap.obj)?.sched.is_none() {
            return Err(Error::NotMapped);
        }
        self.detach_thread(scap.obj)
    }

    /// `SchedControl.Configure`: put time in a SchedContext, or take it
    /// out. Needs the SchedControl capability with WRITE, and WRITE on
    /// the SchedContext. A thread whose time is taken gives up its
    /// revoke.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn configure_sched(
        &mut self,
        control: SlotRef,
        sched: SlotRef,
        time: bool,
    ) -> Result<(), Error> {
        self.written(control, Kind::SchedControl)?;
        let scap = self.written(sched, Kind::SchedContext)?;
        let bound = self.obj(scap.obj)?.sched;
        if let (false, Some((t, _))) = (time, bound) {
            self.give_up(t)?;
        }
        self.obj_mut(scap.obj)?.budget = time;
        Ok(())
    }

    /// `Thread.Resume`. Needs WRITE.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn resume(&mut self, thread: SlotRef) -> Result<(), Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        self.obj_mut(tcap.obj)?.started = true;
        Ok(())
    }

    /// `Thread.Suspend`: the thread stops and gives up its revoke. Needs
    /// WRITE.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn suspend(&mut self, thread: SlotRef) -> Result<(), Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        self.give_up(tcap.obj)?;
        self.obj_mut(tcap.obj)?.started = false;
        Ok(())
    }

    /// Whether the thread can be chosen to run: it exists with a
    /// capability, has been resumed, and has a SchedContext with time.
    /// For checkers and for the kernel's own steps.
    #[must_use]
    pub fn can_run(&self, thread: ObjId) -> bool {
        let Some(t) = self.objs.get(usize::from(thread.0)) else {
            return false;
        };
        let time = t
            .sched
            .and_then(|(s, _)| self.objs.get(usize::from(s.0)))
            .is_some_and(|s| s.budget);
        t.kind == Some(Kind::Thread) && t.caps != 0 && t.started && time
    }

    /// The address space the thread runs in: the one it names, while that
    /// object exists with a capability. For checkers.
    #[must_use]
    pub fn thread_space(&self, thread: ObjId) -> Option<ObjId> {
        let t = self.objs.get(usize::from(thread.0))?;
        let (space, born) = t.space.filter(|_| t.kind == Some(Kind::Thread))?;
        self.objs
            .get(usize::from(space.0))
            .filter(|s| s.kind == Some(Kind::AddressSpace) && s.born == born && s.caps != 0)
            .map(|_| space)
    }

    /// The thread whose revoke in progress is on `slot`. For checkers.
    #[must_use]
    pub fn revoker(&self, slot: SlotRef) -> Option<ObjId> {
        self.slot(slot).ok()?.revoker.map(|(t, _)| t)
    }

    /// Not a call: what the kernel does when a thread with no address
    /// space is next about to run. It has nowhere to return to, so it is
    /// stopped, and its revoke is given up like any stopped thread's.
    ///
    /// # Errors
    /// `WrongKind` if `thread` is not a thread, `BadArgument` if it has
    /// an address space.
    pub fn fault(&mut self, thread: ObjId) -> Result<(), Error> {
        let t = self.objs.get(usize::from(thread.0));
        if t.and_then(|t| t.kind) != Some(Kind::Thread) {
            return Err(Error::WrongKind);
        }
        if self.thread_space(thread).is_some() {
            return Err(Error::BadArgument);
        }
        self.give_up(thread)?;
        self.obj_mut(thread)?.started = false;
        Ok(())
    }

    /// `Revoke` as the call of a thread. The revoke belongs to `caller`
    /// until it is over; one that `caller` had in progress on another
    /// slot is given up, and one that another thread had in progress on
    /// this slot becomes the caller's.
    ///
    /// # Errors
    /// `NotConfigured` if `caller` is not a thread that can run in an
    /// address space (the kernel never sees this: such a thread makes no
    /// calls). Otherwise as [`State::revoke`], and then nothing changed.
    pub fn revoke_as(
        &mut self,
        caller: ObjId,
        slot: SlotRef,
        budget: u32,
    ) -> Result<Progress, Error> {
        if !self.can_run(caller) || self.thread_space(caller).is_none() {
            return Err(Error::NotConfigured);
        }
        let progress = self.revoke(slot, budget)?;
        // A thread has at most one: the earlier one is given up.
        if let Some(old) = self.obj(caller)?.revoking.filter(|o| *o != slot) {
            self.end_revoke(old)?;
        }
        // The revoke may have removed the caller itself, or its time.
        let me = *self.obj(caller)?;
        let s = *self.slot(slot)?;
        if !s.revoking || s.zombie {
            return Ok(progress);
        }
        if !self.can_run(caller) {
            self.end_revoke(slot)?;
            return Ok(progress);
        }
        if let Some((other, _)) = s.revoker.filter(|(t, _)| *t != caller) {
            self.obj_mut(other)?.revoking = None;
        }
        self.slot_mut(slot)?.revoker = Some((caller, me.born));
        self.obj_mut(caller)?.revoking = Some(slot);
        Ok(progress)
    }
}
