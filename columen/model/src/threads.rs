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
//! - **Where it runs.** `SetSpace` puts a copy of the address-space
//!   capability it was given into a slot inside the thread, as a child
//!   of that capability. So the right to run in the space goes when the
//!   capability it came from is revoked, like every other authority got
//!   through a capability (review finding C39-2; a first version only
//!   named the space object, and a holder whose copy was revoked went on
//!   running inside it). The thread keeps the space alive while it holds
//!   that copy, and a revoke from above, of the space or of the memory
//!   it was made from, takes the copy away with everything else. A
//!   thread without it stops at its next step ([`State::fault`]).
//! - **Its revoke.** A revoke in progress belongs to the thread that
//!   began it, and a thread has at most one. It is given up when the
//!   thread can no longer be relied on to finish it: suspended,
//!   destroyed, its SchedContext unbound, emptied or destroyed, or when
//!   it begins a revoke elsewhere. What it removed stays removed (review
//!   finding C3-2). A thread that is only preempted keeps its revoke.
//!
//! - **What it can name.** `SetRoot` does the same with the capability
//!   to its root CNode, in a second slot inside the thread. Every slot
//!   address the thread gives starts there. Losing that capability, or
//!   the one to its address space, ends a wait the thread is in, in the
//!   same step: what it named while waiting it can no longer reach. The
//!   thread's copy may come to be the last capability to the CNode;
//!   then the CNode lives as long as the thread does, and a thread that
//!   loses its last capability in that state is destroyed in steps, as
//!   a CNode is, by whoever deletes or revokes it.
//!
//! A thread and its SchedContext name each other, and both ends are
//! cleared in the same step, whichever goes first: one hop, so bounded.
//! No slot reference a cell can name reaches the thread's own slot.

use crate::state::{Budget, Cap, Error, Halt, Kind, ObjId, Progress, Rights, SlotRef, State};
use crate::wait::Answered;

/// The slots inside a thread: its address space, its root CNode and
/// the frame that is its message buffer.
pub(crate) const THREAD_SLOTS: u16 = 5;

/// The highest level a thread can have (kernel spec §8.3).
pub const MOST_LEVEL: u8 = 63;

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// The capability in `slot`, which must be of `kind` and carry WRITE.
    pub(crate) fn written(&self, slot: SlotRef, kind: Kind) -> Result<Cap, Error> {
        let cap = self.cap(slot)?.ok_or(Error::EmptySlot)?;
        if cap.kind != kind {
            return Err(Error::WrongKind);
        }
        if !cap.rights.contains(Rights::WRITE) {
            return Err(Error::NoRights);
        }
        Ok(cap)
    }

    /// `SchedControl.InterruptTime`, as far as the model has it: who
    /// may ask. What it answers is the clock's, which the model has
    /// not. Needs READ and no more.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn may_ask_interrupts(&self, control: SlotRef) -> Result<(), Error> {
        let cap = self.cap(control)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::SchedControl {
            return Err(Error::WrongKind);
        }
        if !cap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        Ok(())
    }

    /// Give up the thread's revoke in progress, if it has one.
    pub(crate) fn give_up(&mut self, thread: ObjId) -> Result<(), Error> {
        match self.obj(thread)?.revoking {
            Some(slot) => self.end_revoke(slot),
            None => Ok(()),
        }
    }

    /// The last capability to a thread or a SchedContext is gone: the two
    /// let go of each other, and the thread's revoke is given up.
    pub(crate) fn detach_thread(&mut self, id: ObjId) -> Result<(), Error> {
        // One of a pair goes: the other is as any. This comes first: a
        // link that still stood could change over in what follows, and
        // who is ranked by this one is read for what it is now.
        if self.obj(id)?.kind == Some(Kind::SchedContext) {
            self.cut(id)?;
        }
        // Who has a level from this SchedContext has it no longer.
        let ranked = match self.obj(id)?.kind {
            Some(Kind::SchedContext) => self.ranked_by(id)?,
            _ => None,
        };
        // A SchedContext that is lent comes back first.
        if self.obj(id)?.kind == Some(Kind::SchedContext) {
            self.recall(id)?;
        }
        // A thread and its reserve let go of each other.
        if let Some((other, _)) = self.obj(id)?.reserve {
            for one in [other, id] {
                let o = self.obj_mut(one)?;
                o.reserve = None;
                o.cut_for = None;
            }
        }
        let o = *self.obj(id)?;
        let thread = match o.kind {
            Some(Kind::Thread) => Some(id),
            Some(Kind::SchedContext) => o.sched.map(|(t, _)| t),
            _ => return Err(Error::Internal),
        };
        if let Some(t) = thread {
            self.give_up(t)?;
        }
        if o.kind == Some(Kind::Thread) {
            self.cancel_wait(id, Error::Cancelled)?;
        }
        if o.kind == Some(Kind::Thread) && self.slot(Self::space_slot(id))?.cap.is_some() {
            self.clear_leaf(Self::space_slot(id))?;
        }
        for own in [Self::buffer_slot(id), Self::bound_slot(id)] {
            if o.kind == Some(Kind::Thread) && self.slot(own)?.cap.is_some() {
                self.clear_leaf(own)?;
            }
        }
        // Its capabilities to its root CNode and its fault endpoint go
        // too, unless that takes steps: then the thread stays as a
        // zombie until they are done.
        if o.kind == Some(Kind::Thread) {
            for own in [Self::root_slot(id), Self::fault_slot(id)] {
                if self.slot(own)?.cap.is_some() && !self.slot_stays(own)? {
                    self.clear_leaf(own)?;
                }
            }
        }
        // Read now: the end of a wait may have changed which of a pair
        // the thread has (review finding C-SC-21).
        if let Some((other, _)) = self.obj(id)?.sched {
            // A thread that waits with a deadline keeps it on the
            // timer of the core its time was on.
            let (t, s) = if o.kind == Some(Kind::Thread) {
                (id, other)
            } else {
                (other, id)
            };
            let core = self.obj(s)?.core;
            self.obj_mut(t)?.timed = core;
            self.obj_mut(other)?.sched = None;
            self.obj_mut(id)?.sched = None;
            // A thread whose time is taken goes on on its reserve.
            if o.kind == Some(Kind::SchedContext) {
                self.reserve_fits(t)?;
            } else {
                self.cut_if_free(s)?;
            }
        }
        match ranked {
            Some(t) => self.ranks(t),
            None => Ok(()),
        }
    }

    /// The slot inside a thread that holds its address-space capability.
    fn space_slot(thread: ObjId) -> SlotRef {
        SlotRef {
            cnode: thread,
            index: 0,
        }
    }

    /// The slot inside a thread that holds the capability to its
    /// message buffer.
    pub(crate) fn buffer_slot(thread: ObjId) -> SlotRef {
        SlotRef {
            cnode: thread,
            index: 2,
        }
    }

    /// The slot inside a thread that holds the capability to its root
    /// CNode.
    pub(crate) fn root_slot(thread: ObjId) -> SlotRef {
        SlotRef {
            cnode: thread,
            index: 1,
        }
    }

    /// The slot inside a thread that holds the capability to its fault
    /// endpoint.
    pub(crate) fn fault_slot(thread: ObjId) -> SlotRef {
        SlotRef {
            cnode: thread,
            index: 3,
        }
    }

    /// The slot inside a thread that holds the capability to its bound
    /// notification.
    pub(crate) fn bound_slot(thread: ObjId) -> SlotRef {
        SlotRef {
            cnode: thread,
            index: 4,
        }
    }

    /// Whether emptying a thread's own slot takes more than one step: it
    /// holds the last capability to a CNode or to an endpoint threads
    /// wait at, or the zombie of either.
    fn slot_stays(&self, own: SlotRef) -> Result<bool, Error> {
        let s = *self.slot(own)?;
        let Some(cap) = s.cap else {
            return Ok(false);
        };
        let steps = match cap.kind {
            Kind::CNode => true,
            Kind::Endpoint => self.any_waiter(cap.obj)?.is_some(),
            _ => false,
        };
        Ok(s.zombie || (steps && self.obj(cap.obj)?.caps == 1))
    }

    /// Whether the thread cannot go in one step, because one of its own
    /// slots cannot. A thread that loses its last capability in that
    /// state is destroyed in steps, like a CNode.
    pub(crate) fn thread_stays(&self, thread: ObjId) -> Result<bool, Error> {
        Ok(self.slot_stays(Self::root_slot(thread))?
            || self.slot_stays(Self::fault_slot(thread))?)
    }

    /// `Thread.SetRoot`: from now on the slot addresses the thread
    /// gives start from this CNode. Needs WRITE on the thread, and READ,
    /// WRITE and the owner's right on the CNode capability: a thread
    /// reaches every slot of its root CNode for every purpose, which is
    /// what those three allow through a CNode capability (§4.2), and a
    /// call needs what its effect needs. The thread gets a child copy
    /// of the capability in a slot of its own, in place of any earlier
    /// one, so the reach goes when the capability it came from is
    /// revoked (review findings C39-2, C46-1). A wait the thread is in
    /// ends with `Cancelled`: what it named, it named from the old root
    /// (C47-1).
    ///
    /// The earlier root may have been the last capability to its CNode,
    /// or be what is left of one being destroyed. Then this call only
    /// destroys that CNode, a unit of `budget` a step, and answers
    /// `Preempted` also when the last step is done: the call made again
    /// finds the slot empty and sets the root. So a call that is
    /// refused has changed nothing, and no call has to undo a
    /// destruction (the kernel cannot). The thread has no root until
    /// then. If that CNode held the last capability to the thread, the
    /// thread is destroyed with it, and the call made again finds no
    /// thread.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `RevokeInProgress` and `TooDeep` as for a copy. A refused call
    /// changes nothing.
    pub fn set_root(
        &mut self,
        thread: SlotRef,
        cnode: SlotRef,
        budget: u32,
    ) -> Result<Progress, Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        let ccap = self.written(cnode, Kind::CNode)?;
        let all = Rights::READ.union(Rights::WRITE).union(Rights::REVOKE);
        if !ccap.rights.contains(all) {
            return Err(Error::NoRights);
        }
        let own = Self::root_slot(tcap.obj);
        if self.slot_stays(own)? {
            self.cancel_wait(tcap.obj, Error::Cancelled)?;
            let mut b = Budget::new(budget);
            return match self.remove_slot(own, &mut b) {
                Ok(()) | Err(Halt::Preempted) => Ok(Progress::Preempted),
                Err(Halt::Fault(e)) => Err(e),
            };
        }
        // Tried on a copy, so that a refusal leaves the earlier choice.
        let mut next = self.clone();
        next.cancel_wait(tcap.obj, Error::Cancelled)?;
        if next.slot(own)?.cap.is_some() {
            next.clear_leaf(own)?;
        }
        let mask = Rights::READ.union(Rights::WRITE);
        next.derive_into(cnode, own, mask, None, None, None)?;
        *self = next;
        Ok(Progress::Done)
    }

    /// The root CNode of the thread: the one its own capability names.
    #[must_use]
    pub fn thread_root(&self, thread: ObjId) -> Option<ObjId> {
        let t = self.objs.get(usize::from(thread.0))?;
        if t.kind != Some(Kind::Thread) {
            return None;
        }
        let s = self.slot(Self::root_slot(thread)).ok()?;
        s.cap.filter(|_| !s.zombie && !t.dying).map(|c| c.obj)
    }

    /// `Thread.SetSpace`: the thread runs in this address space from now
    /// on. Needs WRITE on the thread, and READ and WRITE on the address
    /// space, since what runs there reads and writes it. The thread gets
    /// a child copy of the capability, without the owner's right, in
    /// place of any earlier one. A wait the thread is in ends with
    /// `Cancelled` (review finding C47-1).
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind` (also for a DMA domain),
    /// `NoRights`; `RevokeInProgress` and `TooDeep` as for a copy. A
    /// refused call changes nothing.
    pub fn set_space(&mut self, thread: SlotRef, space: SlotRef) -> Result<(), Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        let scap = self.written(space, Kind::AddressSpace)?;
        if !scap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        let own = Self::space_slot(tcap.obj);
        // Tried on a copy, so that a refusal leaves the earlier choice.
        let mut next = self.clone();
        next.cancel_wait(tcap.obj, Error::Cancelled)?;
        if next.slot(own)?.cap.is_some() {
            next.clear_leaf(own)?;
        }
        let mask = Rights::READ.union(Rights::WRITE);
        next.derive_into(space, own, mask, None, None, None)?;
        *self = next;
        Ok(())
    }

    /// `Thread.SetIPCBuffer` (kernel spec §6.1.3): the frame is the
    /// thread's message buffer from now on, which the kernel writes
    /// what a message has beyond its registers into. Needs WRITE on
    /// the thread, and READ and WRITE on the frame. The thread gets a
    /// child copy of the capability, without the owner's right, in
    /// place of any earlier one, so a revoke of the frame from above
    /// takes the buffer away. While it is set the buffer counts as a
    /// mapping to write: the frame is not sealed and not run. A wait
    /// the thread is in ends with `Cancelled`.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `NoRights`; `WrongKind` for
    /// anything but a frame of the smallest size that is ordinary
    /// memory (not a device's, not the page the kernel publishes);
    /// `Sealed`, and `MappingConflict` for a frame that is mapped to
    /// run, as a mapping to write would get; `RevokeInProgress` and
    /// `TooDeep` as for a copy. A refused call changes nothing.
    pub fn set_buffer(&mut self, thread: SlotRef, frame: SlotRef) -> Result<(), Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        let fcap = self.written(frame, Kind::Frame)?;
        if !fcap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        let fo = *self.obj(fcap.obj)?;
        if fo.device || fo.published || fo.bits != crate::state::FRAME_BITS {
            return Err(Error::WrongKind);
        }
        if fo.sealed {
            return Err(Error::Sealed);
        }
        if fo.executors != 0 {
            return Err(Error::MappingConflict);
        }
        let own = Self::buffer_slot(tcap.obj);
        // Tried on a copy, so that a refusal leaves the earlier choice.
        let mut next = self.clone();
        next.cancel_wait(tcap.obj, Error::Cancelled)?;
        if next.slot(own)?.cap.is_some() {
            next.clear_leaf(own)?;
        }
        let mask = Rights::READ.union(Rights::WRITE);
        next.derive_into(frame, own, mask, None, None, None)?;
        let o = next.obj_mut(fcap.obj)?;
        o.cpu_writers = o.cpu_writers.checked_add(1).ok_or(Error::Internal)?;
        *self = next;
        Ok(())
    }

    /// `Thread.SetFaultEndpoint` (kernel spec §4.3a): from now on the
    /// thread's faults are reported at this endpoint; `None` for
    /// nowhere. Needs WRITE on the thread and WRITE on the endpoint.
    /// The thread gets a child copy of the capability, to send with and
    /// with its badge, in a slot of its own, in place of any earlier
    /// one: what runs in the thread needs no capability to its handler,
    /// and a revoke of the one the copy came from leaves its faults
    /// unheard (review finding C-F-5). A fault that waits to be heard
    /// through the earlier one is reported afresh; no other wait of the
    /// thread's ends.
    ///
    /// The earlier copy may have been the last capability to its
    /// endpoint. While threads wait there this call only wakes them, a
    /// unit of `budget` each, and answers `Preempted`, as
    /// [`State::set_root`] does over the last capability to a CNode.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `RevokeInProgress` and `TooDeep` as for a copy. A refused call
    /// changes nothing.
    pub fn set_fault_endpoint(
        &mut self,
        thread: SlotRef,
        endpoint: Option<SlotRef>,
        budget: u32,
    ) -> Result<Progress, Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        if let Some(endpoint) = endpoint {
            self.written(endpoint, Kind::Endpoint)?;
        }
        let own = Self::fault_slot(tcap.obj);
        if self.slot_stays(own)? {
            let mut b = Budget::new(budget);
            return match self.remove_slot(own, &mut b) {
                Ok(()) | Err(Halt::Preempted) => Ok(Progress::Preempted),
                Err(Halt::Fault(e)) => Err(e),
            };
        }
        // Tried on a copy, so that a refusal leaves the earlier choice.
        let mut next = self.clone();
        if next.slot(own)?.cap.is_some() {
            next.clear_leaf(own)?;
        }
        if let Some(endpoint) = endpoint {
            next.derive_into(endpoint, own, Rights::WRITE, None, None, None)?;
        }
        *self = next;
        Ok(Progress::Done)
    }

    /// The endpoint the thread's faults are reported at, if there is one
    /// that is not being destroyed.
    #[must_use]
    pub fn fault_endpoint(&self, thread: ObjId) -> Option<ObjId> {
        let t = self.objs.get(usize::from(thread.0))?;
        if t.kind != Some(Kind::Thread) {
            return None;
        }
        let s = self.slot(Self::fault_slot(thread)).ok()?;
        s.cap.filter(|_| !s.zombie).map(|c| c.obj)
    }

    /// The thread named by the capability in `thread`, held with the
    /// owner's right and `more`, if its saved registers are what it
    /// runs with next: it has not been resumed, or it waits for its
    /// fault to be answered, which no end of that wait gives an
    /// answer (kernel spec §4.3b).
    fn registers_of_stopped(&self, thread: SlotRef, more: Rights) -> Result<ObjId, Error> {
        let cap = self.cap(thread)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::Thread {
            return Err(Error::WrongKind);
        }
        if !cap.rights.contains(Rights::REVOKE.union(more)) {
            return Err(Error::NoRights);
        }
        let t = self.obj(cap.obj)?;
        let fault = matches!(
            t.wait,
            Some(
                crate::Wait::Calling { fault: true, .. }
                    | crate::Wait::Answering { fault: true, .. }
            )
        );
        if t.started && !fault {
            return Err(Error::NotReady);
        }
        Ok(cap.obj)
    }

    /// `Thread.ReadRegisters` (kernel spec §4.3b): the thread whose
    /// registers the caller is given. Needs READ and the owner's
    /// right, and a thread that does not run on what is read. The
    /// model keeps no registers: what they are is the hardware
    /// layer's.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`,
    /// `NotReady`.
    pub fn read_registers(&self, thread: SlotRef) -> Result<ObjId, Error> {
        self.registers_of_stopped(thread, Rights::READ)
    }

    /// `Thread.WriteRegisters` (kernel spec §4.3b): the thread whose
    /// registers are written. Needs WRITE and the owner's right. Of
    /// a thread that has not been resumed, an answer it has yet to
    /// take is dropped, with what it was to be told beside it: the
    /// owner's write wins (rule S-1f, review finding C-IPC-6).
    ///
    /// # Errors
    /// As [`State::read_registers`].
    pub fn write_registers(&mut self, thread: SlotRef) -> Result<ObjId, Error> {
        let id = self.registers_of_stopped(thread, Rights::WRITE)?;
        let t = self.obj_mut(id)?;
        if !t.started {
            t.answer = None;
            t.untold = Answered::Whole;
        }
        Ok(id)
    }

    /// `Thread.ReadFaults` (kernel spec §4.3a): whether the thread
    /// named by the capability has an endpoint its faults are reported
    /// at, and how many it has had. Needs READ.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn read_faults(&self, thread: SlotRef) -> Result<(bool, u32), Error> {
        let cap = self.cap(thread)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::Thread {
            return Err(Error::WrongKind);
        }
        if !cap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        self.faults_of(cap.obj).ok_or(Error::Internal)
    }

    /// `Thread.BindNotification` (kernel spec §6.3a): from now on,
    /// while the thread waits to receive at an endpoint it also has
    /// the waiter's place at this notification, and a signal there ends
    /// the receive; `None` for none. Needs WRITE on the thread and READ
    /// on the notification. The thread gets a child copy of the
    /// capability, to take bits with, in a slot of its own, in place of
    /// any earlier one: what runs in the thread needs no capability to
    /// it. A receive the thread waits in listens to no notification from
    /// this call on, whatever is named: the place it had there is free,
    /// in this one step, the receive goes on, and the next follows the
    /// new choice.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `RevokeInProgress` and `TooDeep` as for a copy. A refused call
    /// changes nothing.
    pub fn bind_notification(
        &mut self,
        thread: SlotRef,
        notification: Option<SlotRef>,
    ) -> Result<(), Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        if let Some(at) = notification {
            let cap = self.cap(at)?.ok_or(Error::EmptySlot)?;
            if cap.kind != Kind::Notification {
                return Err(Error::WrongKind);
            }
            if !cap.rights.contains(Rights::READ) {
                return Err(Error::NoRights);
            }
        }
        let own = Self::bound_slot(tcap.obj);
        // Tried on a copy, so that a refusal leaves the earlier choice.
        let mut next = self.clone();
        next.stop_listening(tcap.obj)?;
        if next.slot(own)?.cap.is_some() {
            next.clear_leaf(own)?;
        }
        if let Some(at) = notification {
            next.derive_into(at, own, Rights::READ, None, None, None)?;
        }
        *self = next;
        Ok(())
    }

    /// The notification the thread is bound to, which it listens to
    /// while it receives.
    #[must_use]
    pub fn bound_of(&self, thread: ObjId) -> Option<ObjId> {
        let t = self.objs.get(usize::from(thread.0))?;
        if t.kind != Some(Kind::Thread) {
            return None;
        }
        let s = self.slot(Self::bound_slot(thread)).ok()?;
        s.cap.map(|c| c.obj)
    }

    /// Whether the thread's last receive was answered at once by the
    /// bits of its bound notification. For checkers.
    #[must_use]
    pub fn heard_last(&self, thread: ObjId) -> bool {
        self.objs
            .get(usize::from(thread.0))
            .is_some_and(|t| t.kind == Some(Kind::Thread) && t.heard)
    }

    /// How the answer of the thread's last `ReplyRecv` went, where it
    /// has yet to be told: `Whole` is nothing to tell. For checkers.
    #[must_use]
    pub fn untold_of(&self, thread: ObjId) -> Answered {
        self.objs
            .get(usize::from(thread.0))
            .filter(|t| t.kind == Some(Kind::Thread))
            .map_or(Answered::Whole, |t| t.untold)
    }

    /// The thread's answer went as `answered` says and its receive
    /// follows: it is told with how that receive ends, when that is
    /// delivered. `Whole` takes it back, for a receive refused at
    /// once.
    ///
    /// # Errors
    /// `WrongKind` if `thread` is not a thread.
    pub fn tell_later(&mut self, thread: ObjId, answered: Answered) -> Result<(), Error> {
        if self.obj(thread)?.kind != Some(Kind::Thread) {
            return Err(Error::WrongKind);
        }
        self.obj_mut(thread)?.untold = answered;
        Ok(())
    }

    /// Whether the thread's faults are reported anywhere, and how many
    /// it has had. For checkers.
    #[must_use]
    pub fn faults_of(&self, thread: ObjId) -> Option<(bool, u32)> {
        let t = self.objs.get(usize::from(thread.0))?;
        (t.kind == Some(Kind::Thread)).then(|| (self.fault_endpoint(thread).is_some(), t.faults))
    }

    /// The frame that is the thread's message buffer. For checkers.
    #[must_use]
    pub fn thread_buffer(&self, thread: ObjId) -> Option<ObjId> {
        let t = self.objs.get(usize::from(thread.0))?;
        if t.kind != Some(Kind::Thread) {
            return None;
        }
        let cap = self.slot(Self::buffer_slot(thread)).ok()?.cap?;
        Some(cap.obj)
    }

    /// A thread's buffer slot is about to lose its capability: the
    /// kernel writes the frame no longer, and it counts one writer
    /// less. Any other slot: nothing.
    pub(crate) fn unbuffer(&mut self, node: SlotRef) -> Result<(), Error> {
        if node != Self::buffer_slot(node.cnode) || self.obj(node.cnode)?.kind != Some(Kind::Thread)
        {
            return Ok(());
        }
        let Some(cap) = self.slot(node)?.cap else {
            return Ok(());
        };
        let o = self.obj_mut(cap.obj)?;
        o.cpu_writers = o.cpu_writers.checked_sub(1).ok_or(Error::Internal)?;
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
        if t.sched.is_some()
            || s.sched.is_some()
            || s.lent.is_some()
            || s.reserve.is_some()
            || s.rests
            || self.has_lent(tcap.obj)?
        {
            return Err(Error::AlreadyMapped);
        }
        self.obj_mut(tcap.obj)?.sched = Some((scap.obj, s.born));
        self.obj_mut(scap.obj)?.sched = Some((tcap.obj, t.born));
        self.ranks(tcap.obj)?;
        self.first_again(tcap.obj)?;
        self.woke(tcap.obj)?;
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
        let s = self.obj(scap.obj)?;
        // A reserve stops being one, and is taken from its thread if
        // the thread runs on it.
        if let Some((thread, _)) = s.reserve {
            return self.clear_reserve(thread);
        }
        // A second is nobody's; a first is taken whichever of the two
        // is current.
        let at = match s.second {
            Some(_) if !s.is_first => return Err(Error::NotMapped),
            Some((other, _)) if s.rests => self.obj(other)?,
            _ => s,
        };
        if at.sched.is_none() && at.lent.is_none() {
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
        let s = self.obj(scap.obj)?;
        // A reserve keeps time in it (review finding C-L-16).
        if !time && s.reserve.is_some() {
            return Err(Error::AlreadyBound);
        }
        // No time is no pair (kernel spec §8.4, points 8 and 9), and
        // a first that nobody has is being handed on.
        let free = s.is_first && !s.rests && s.sched.is_none() && s.lent.is_none();
        if !time || free {
            self.cut(scap.obj)?;
        }
        let s = self.obj(scap.obj)?;
        let (bound, paired) = (s.sched, s.second);
        if let (false, Some((t, _))) = (time, bound) {
            self.give_up(t)?;
        }
        let s = self.obj_mut(scap.obj)?;
        s.budget = time;
        // Time without an end: nothing is counted or filled again.
        s.slice = None;
        s.left = 0;
        s.whole = 0;
        s.owes = 0;
        s.cut_left = 0;
        s.turns_owed = 0;
        s.period = None;
        s.ended = 0;
        s.until = None;
        if let (true, Some((t, _))) = (time, bound) {
            self.woke(t)?;
        }
        // Whoever was held goes on on this one.
        if let Some((other, _)) = paired {
            if self.obj(scap.obj)?.rests {
                self.go_on(other)?;
            }
        }
        Ok(())
    }

    /// `Thread.SetPriority`: the thread's level, until the time it has
    /// its level from is another or is given another. Needs WRITE on
    /// the thread and on `authority`, a thread whose most bounds the
    /// level: whoever sets levels for others says on whose behalf, and
    /// is not talked into using its own (review finding C-P-1). The
    /// thread's own most stays what its time gave it.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`, also for a
    /// level above the authority's most; `BadArgument` for one there
    /// is not.
    pub fn set_priority(
        &mut self,
        thread: SlotRef,
        level: u8,
        authority: SlotRef,
    ) -> Result<(), Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        let acap = self.written(authority, Kind::Thread)?;
        if level > MOST_LEVEL {
            return Err(Error::BadArgument);
        }
        if level > self.obj(acap.obj)?.most {
            return Err(Error::NoRights);
        }
        self.has_level(tcap.obj, level)
    }

    /// `SchedControl.SetPriority`: the level and the most that go with
    /// the SchedContext. Whoever is given that time is given them with
    /// it: [`State::bind_sched`] and [`State::set_reserve`] hand them
    /// to the thread, and a thread that has the time already has them
    /// at once. Of time that is lent that is the caller it was first
    /// lent by: a lend changes no level. Needs WRITE on both.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`,
    /// `BadArgument`.
    pub fn set_sched_priority(
        &mut self,
        control: SlotRef,
        sched: SlotRef,
        level: u8,
        most: u8,
    ) -> Result<(), Error> {
        self.written(control, Kind::SchedControl)?;
        let scap = self.written(sched, Kind::SchedContext)?;
        if level > most || most > MOST_LEVEL {
            return Err(Error::BadArgument);
        }
        let s = self.obj_mut(scap.obj)?;
        s.level = level;
        s.most = most;
        match self.ranked_by(scap.obj)? {
            Some(t) => self.ranks(t),
            None => Ok(()),
        }
    }

    /// The SchedContext a thread has its level and its most from: the
    /// one it was bound to, also while that is lent; without one its
    /// reserve; `None` for neither.
    pub(crate) fn ranks_by(&self, thread: ObjId) -> Result<Option<ObjId>, Error> {
        let t = self.obj(thread)?;
        let reserve = t.reserve.map(|(r, _)| r);
        // Time it holds of its own, not lent to it.
        if let Some((s, _)) = t.sched.filter(|(s, _)| Some(*s) != reserve) {
            if self.obj(s)?.lent.is_none() {
                return Ok(Some(s));
            }
        }
        // Time of its own that it has lent.
        if let Some(crate::wait::Wait::Answering { reply, .. }) = t.wait {
            if let Some((s, _)) = self.obj(reply.0)?.lent {
                if self.first_lender(s)? == Some(thread) {
                    return Ok(Some(s));
                }
            }
        }
        Ok(reserve)
    }

    /// The thread that has its level and its most from the
    /// SchedContext, if one has.
    pub(crate) fn ranked_by(&self, sched: ObjId) -> Result<Option<ObjId>, Error> {
        let s = self.obj(sched)?;
        let had = match self.first_lender(sched)? {
            Some(caller) => Some(caller),
            None => s.reserve.or(s.sched).map(|(t, _)| t),
        };
        match had {
            Some(t) if self.ranks_by(t)? == Some(sched) => Ok(Some(t)),
            _ => Ok(None),
        }
    }

    /// The thread has the level and the most of the SchedContext it
    /// has them from, which is another now or has others: nought and
    /// nought without one, so that none is left over (review finding
    /// C-P-2).
    pub(crate) fn ranks(&mut self, thread: ObjId) -> Result<(), Error> {
        let (level, most) = match self.ranks_by(thread)? {
            Some(s) => {
                let s = self.obj(s)?;
                (s.level, s.most)
            }
            None => (0, 0),
        };
        self.obj_mut(thread)?.most = most;
        self.has_level(thread, level)
    }

    /// The thread has the level from now on. In a queue it joins the
    /// tail of the new level's.
    fn has_level(&mut self, thread: ObjId, level: u8) -> Result<(), Error> {
        let t = self.obj_mut(thread)?;
        if t.level == level {
            return Ok(());
        }
        t.level = level;
        t.queued = None;
        self.stamp_woken(thread)
    }

    /// The level and the most of a thread, or those a SchedContext
    /// gives. For checkers.
    #[must_use]
    pub fn priority_of(&self, id: ObjId) -> Option<(u8, u8)> {
        self.objs
            .get(usize::from(id.0))
            .filter(|t| matches!(t.kind, Some(Kind::Thread | Kind::SchedContext)))
            .map(|t| (t.level, t.most))
    }

    /// `Thread.Resume`. Needs WRITE.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn resume(&mut self, thread: SlotRef) -> Result<(), Error> {
        let tcap = self.written(thread, Kind::Thread)?;
        self.obj_mut(tcap.obj)?.started = true;
        self.woke(tcap.obj)?;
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
        self.cancel_wait(tcap.obj, Error::Cancelled)?;
        self.obj_mut(tcap.obj)?.started = false;
        Ok(())
    }

    /// Whether the thread can be chosen to run: it exists with a
    /// capability, has been resumed, and has a SchedContext with time.
    /// For checkers and for the kernel's own steps.
    #[must_use]
    pub fn can_run(&self, thread: ObjId) -> bool {
        let spent = self
            .objs
            .get(usize::from(thread.0))
            .and_then(|t| t.sched)
            .and_then(|(s, _)| self.objs.get(usize::from(s.0)))
            .is_some_and(|s| s.slice.is_some() && s.left == 0);
        self.runs_in_time(thread) && !spent
    }

    /// Whether the thread can run now or will when its budget is
    /// filled: [`State::can_run`] but for a budget of which nothing
    /// is left. What a core that runs the thread is judged by: an
    /// empty budget is no stop, the core finds it when it counts.
    #[must_use]
    pub fn runs_in_time(&self, thread: ObjId) -> bool {
        let Some(t) = self.objs.get(usize::from(thread.0)) else {
            return false;
        };
        let time = t
            .sched
            .and_then(|(s, _)| self.objs.get(usize::from(s.0)))
            .is_some_and(|s| s.budget);
        t.kind == Some(Kind::Thread)
            && t.caps != 0
            && !t.dying
            && t.started
            && time
            && t.wait.is_none()
    }

    /// The address space the thread runs in: the one its own capability
    /// names. For checkers.
    #[must_use]
    pub fn thread_space(&self, thread: ObjId) -> Option<ObjId> {
        let t = self.objs.get(usize::from(thread.0))?;
        if t.kind != Some(Kind::Thread) {
            return None;
        }
        let cap = self.slot(Self::space_slot(thread)).ok()?.cap?;
        Some(cap.obj)
    }

    /// The thread whose revoke in progress is on `slot`. For checkers.
    #[must_use]
    pub fn revoker(&self, slot: SlotRef) -> Option<ObjId> {
        self.slot(slot).ok()?.revoker.map(|(t, _)| t)
    }

    /// Not a call: what the kernel does when a thread with no address
    /// space is next about to run. It has nowhere to return to, so it is
    /// stopped.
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
        // It has no revoke to give up: that went with its address space.
        self.obj_mut(thread)?.started = false;
        Ok(())
    }

    /// `Revoke` as the call of a thread. The revoke belongs to `caller`
    /// until it is over; one that `caller` had in progress on another
    /// slot is given up, and one that another thread had in progress on
    /// this slot becomes the caller's if this call removed something (a
    /// call that does no work takes nothing over, or a thread could take
    /// a revoke only to drop it, review finding C39-4).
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
        self.validate(slot)?;
        let held = |s: &Self| s.slot_refs().filter(|(_, x)| x.cap.is_some()).count();
        let (caps, begun) = (held(self), self.slot(slot)?.revoking);
        let progress = self.revoke(slot, budget)?;
        let worked = held(self) != caps;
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
        if !self.can_run(caller) || self.thread_space(caller).is_none() {
            self.end_revoke(slot)?;
            return Ok(progress);
        }
        if begun && !worked && s.revoker.map(|(t, _)| t) != Some(caller) {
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
