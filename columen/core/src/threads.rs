//! Threads and the right to run (kernel spec §3.2, §3.3, §6.2; the
//! model's `threads.rs`), as far as the capability space knows them.
//!
//! A thread's body begins with slots laid out as a CNode's are: the
//! kernel's own, and those of its address space, its root CNode, its
//! message buffer and its fault endpoint. No name a cell can give
//! reaches them. `SetSpace`, `SetRoot`, `SetIPCBuffer` and
//! `SetFaultEndpoint` put a child copy of the capability they were
//! given there, so what the thread may use goes when that capability
//! is revoked, and each such slot names its thread, so that whoever
//! empties it can end what the thread can then no longer finish. A
//! thread whose own slot holds the last capability to a CNode, or to
//! an endpoint threads wait at, is destroyed in steps, as a CNode is,
//! by the same code.
//!
//! Three links have two ends here, and each is checked at both ends
//! whenever it is followed: a thread and its SchedContext, a thread
//! and the slot of its revoke, a thread's slot and the thread.
//!
//! Waiting is in `wait.rs`. Not here yet: which core runs what (K5).

use crate::handle::{CapWord, Header, SlotAt};
use crate::kernel::{
    finish, has, Budget, Halt, Kernel, Progress, SlotName, Stop, LEAF_ROUNDS, MAX_DEPTH,
};
use crate::layout::{sched, thread};
use crate::mem::{within, Fault, Mem};
use crate::object::Waiting;
use columen_abi::{Access, Error, ObjectType, Rights};

impl<M: Mem> Kernel<M> {
    /// The capability in `name`, which must be of `kind` and carry the
    /// write right.
    pub(crate) fn written(&self, name: SlotName, kind: ObjectType) -> Result<CapWord, Stop> {
        self.held(name, kind, Rights::WRITE)
    }

    /// The capability in `name`, which must be of `kind` and carry
    /// `right`: a call needs what its effect needs, and one that only
    /// reads needs the read right and no more.
    pub(crate) fn held(
        &self,
        name: SlotName,
        kind: ObjectType,
        right: Rights,
    ) -> Result<CapWord, Stop> {
        let at = self.validate(name)?;
        let cap = self
            .cap(at)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if cap.kind != kind {
            return Err(Error::WrongKind.into());
        }
        if !has(cap.rights, right) {
            return Err(Error::NoRights.into());
        }
        Ok(cap)
    }

    /// Give up the thread's revoke in progress, if it has one. What it
    /// removed stays removed.
    pub(crate) fn give_up(&mut self, thread: Header) -> Result<(), Fault> {
        match thread.revoking(&self.mem, self.keys)? {
            Some(at) => self.end_revoke(at),
            None => Ok(()),
        }
    }

    /// The slot `node` is about to be emptied, or has just become a
    /// zombie. If it is one of a thread's own, the thread has lost its
    /// address space or its root CNode and can finish neither a
    /// revoke nor a wait: both end here. Without its message buffer
    /// it can do both; what it then cannot send or take is judged
    /// where it is met (kernel spec §6.1.3), and the frame counts one
    /// writer less.
    pub(crate) fn bereave(&mut self, node: SlotAt) -> Result<(), Fault> {
        match node.holder(&self.mem, self.keys)? {
            Some(h) if h.kind(&self.mem)? == ObjectType::IrqHandler => self.handler_lost(h),
            Some(thread) if node == SlotAt::in_thread(&self.mem, thread, thread::BUFFER)? => {
                let f = self.cap(node)?.ok_or(Fault::Corrupt(node.at()))?.object;
                let fewer = f
                    .cpu_writers(&self.mem)?
                    .checked_sub(1)
                    .ok_or(Fault::Corrupt(f.at()))?;
                f.set_cpu_writers(&mut self.mem, fewer)
            }
            // A fault that waits at the endpoint to be heard is no
            // longer reported there: the thread runs its instruction
            // again. One a handler holds is answered.
            Some(thread) if node == SlotAt::in_thread(&self.mem, thread, thread::FAULT)? => {
                match thread.wait(&self.mem, self.keys)? {
                    Some(Waiting::Calling(_)) if self.fault_wait(thread)? => {
                        self.cancel_wait(thread, Error::Cancelled)
                    }
                    _ => Ok(()),
                }
            }
            // A receive that listens to its notification ends as a
            // wait there does when the notification is gone.
            Some(thread) if node == SlotAt::in_thread(&self.mem, thread, thread::BOUND)? => {
                match thread.listens(&self.mem, self.keys)? {
                    Some(_) => self.cancel_wait(thread, Error::PeerGone),
                    None => Ok(()),
                }
            }
            Some(thread) => {
                self.give_up(thread)?;
                self.cancel_wait(thread, Error::Cancelled)
            }
            None => Ok(()),
        }
    }

    /// Whether emptying one of a thread's own slots takes more than
    /// one step: it holds the last capability to a CNode or to an
    /// endpoint threads wait at, or the zombie of either.
    fn slot_stays(&self, own: SlotAt) -> Result<bool, Fault> {
        let Some(cap) = self.cap(own)? else {
            return Ok(false);
        };
        let steps = match cap.kind {
            ObjectType::CNode => true,
            ObjectType::Endpoint => cap.object.queue(&self.mem, self.keys)?.is_some(),
            _ => false,
        };
        Ok(cap.zombie || (steps && cap.object.caps(&self.mem)? == 1))
    }

    /// Whether the thread cannot go in one step, because one of its
    /// own slots cannot.
    pub(crate) fn thread_stays(&self, thread: Header) -> Result<bool, Fault> {
        for index in [thread::ROOT, thread::FAULT] {
            if self.slot_stays(SlotAt::in_thread(&self.mem, thread, index)?)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The last capability to a thread or a SchedContext is gone, or a
    /// SchedContext is taken from its thread: the two let go of each
    /// other, and the thread's revoke is given up. A thread also lets
    /// go of its address space, and of its root CNode and its fault
    /// endpoint unless that takes steps: then it stays as a zombie
    /// until they are done.
    ///
    /// `rounds` is the count [`Kernel::clear_leaf`] was given: each of
    /// the thread's own slots that is emptied takes one from it, and
    /// with none left the kernel's memory is not what it must be,
    /// since none of the slots ever holds a thread.
    pub(crate) fn detach_thread(&mut self, h: Header, rounds: u8) -> Result<(), Fault> {
        let kind = h.kind(&self.mem)?;
        // One of a pair goes: the other is as any. This comes first: a
        // link that still stood could change over in what follows, and
        // who is ranked by this one is read for what it is now.
        if kind == ObjectType::SchedContext {
            self.cut(h)?;
        }
        // Who has a level from this SchedContext has it no longer.
        let ranked = if kind == ObjectType::SchedContext {
            self.ranked_by(h)?
        } else {
            None
        };
        // A SchedContext that is lent comes back first.
        if kind == ObjectType::SchedContext {
            self.recall(h)?;
        }
        // A thread and its reserve let go of each other.
        if let Some(r) = h.reserve(&self.mem, self.keys)? {
            r.set_reserve(&mut self.mem, None)?;
            h.set_reserve(&mut self.mem, None)?;
            let server = if h.kind(&self.mem)? == ObjectType::Thread {
                h
            } else {
                r
            };
            self.set_cut_for(server, None)?;
        }
        let thread = match kind {
            ObjectType::Thread => Some(h),
            ObjectType::SchedContext => h.sched(&self.mem, self.keys)?,
            _ => return Err(Fault::Corrupt(h.at())),
        };
        if let Some(t) = thread {
            self.give_up(t)?;
        }
        if kind == ObjectType::Thread {
            self.cancel_wait(h, Error::Cancelled)?;
            let space = SlotAt::in_thread(&self.mem, h, thread::SPACE)?;
            if !space.is_empty(&self.mem)? {
                let fewer = rounds.checked_sub(1).ok_or(Fault::Corrupt(h.at()))?;
                self.clear_leaf(space, fewer)?;
            }
            for index in [thread::BUFFER, thread::BOUND] {
                let own = SlotAt::in_thread(&self.mem, h, index)?;
                if !own.is_empty(&self.mem)? {
                    let fewer = rounds.checked_sub(1).ok_or(Fault::Corrupt(h.at()))?;
                    self.clear_leaf(own, fewer)?;
                }
            }
            for index in [thread::ROOT, thread::FAULT] {
                let own = SlotAt::in_thread(&self.mem, h, index)?;
                if !own.is_empty(&self.mem)? && !self.slot_stays(own)? {
                    let fewer = rounds.checked_sub(1).ok_or(Fault::Corrupt(h.at()))?;
                    self.clear_leaf(own, fewer)?;
                }
            }
        }
        // Read now: the end of a wait may have changed which of a pair
        // the thread has (review finding C-SC-21).
        let other = h.sched(&self.mem, self.keys)?;
        if let Some(o) = other {
            // A deadline of the thread's stays on the core its time
            // was on.
            if let Some(t) = thread {
                let s = if kind == ObjectType::Thread { o } else { h };
                self.timer_stays(t, s.sched_core(&self.mem)?)?;
            }
            o.set_sched(&mut self.mem, None)?;
            h.set_sched(&mut self.mem, None)?;
        }
        match (kind, thread) {
            (ObjectType::Thread, _) => {
                self.unready(h)?;
                match other {
                    Some(s) => self.cut_if_free(s),
                    None => Ok(()),
                }
            }
            // Lent time that was called back came to its lender and
            // is taken in this same step: the queue that lender
            // joined for a moment has gained nothing.
            (_, Some(t)) => self.out_of_time(t),
            _ => Ok(()),
        }?;
        match ranked {
            Some(t) => self.ranks(t),
            None => Ok(()),
        }
    }

    /// Put a child copy of the capability in `src` into the thread's
    /// own slot `index`, in place of what is there, which goes in one
    /// step. Everything that could refuse the copy is checked first, as
    /// things will be once the earlier capability is gone: emptying the
    /// slot gives up the thread's revoke, and nothing else that the
    /// checks read. Emptying the slot of the message buffer, of the
    /// fault endpoint or of the bound notification gives up nothing; a
    /// new fault endpoint ends no wait but that of a fault reported at
    /// the earlier one ([`Kernel::bereave`]), and a new notification
    /// ends none.
    fn set_own(&mut self, t: Header, index: u32, src: SlotName, from: CapWord) -> Result<(), Stop> {
        let own = SlotAt::in_thread(&self.mem, t, index)?;
        let s = self.validate(src)?;
        // Losing one of these ends no revoke of the thread's.
        let spared = matches!(index, thread::BUFFER | thread::FAULT | thread::BOUND);
        let ended = if spared || own.is_empty(&self.mem)? {
            None
        } else {
            match t.revoking(&self.mem, self.keys)? {
                Some(at) => self.cap(at)?.map(|c| c.object),
                None => None,
            }
        };
        if self.blocked_but(from.object, ended)? || self.blocked_but(t, ended)? {
            return Err(Error::RevokeInProgress.into());
        }
        if self.depth(s)? >= MAX_DEPTH {
            return Err(Error::TooDeep.into());
        }
        if from.object.caps(&self.mem)? == u32::MAX {
            return Err(Error::NoMemory.into());
        }
        // Commit. Nothing below is refused. What the thread named for
        // a wait it named from the slot's earlier content, or to run
        // where it no longer will: the wait ends (review finding
        // C47-1).
        match index {
            thread::FAULT => {}
            thread::BOUND => self.stop_listening(t)?,
            _ => self.cancel_wait(t, Error::Cancelled)?,
        }
        if !own.is_empty(&self.mem)? {
            self.clear_leaf(own, LEAF_ROUNDS)?;
        }
        // Faults are sent through the thread's own, never received,
        // and bits are taken, never signalled.
        let mask = match index {
            thread::FAULT => Rights::WRITE,
            thread::BOUND => Rights::READ,
            _ => Rights::READ.union(Rights::WRITE),
        };
        match self.derive_into(src, own, t, mask, None, None) {
            Ok(()) => Ok(()),
            Err(Stop::Refused(_)) => Err(Fault::Corrupt(own.at()).into()),
            Err(fault) => Err(fault),
        }
    }

    /// `Thread.SetSpace`: the thread runs in this address space from
    /// now on. Needs the write right on the thread, and the read and
    /// write rights on the address space, since what runs there reads
    /// and writes it. The thread gets a child copy of the capability,
    /// without the owner's right, in place of any earlier one.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind` (also for a DMA domain),
    /// `NoRights`; `RevokeInProgress` and `TooDeep` as for a copy.
    pub fn set_space(&mut self, thread: SlotName, space: SlotName) -> Result<(), Stop> {
        let tcap = self.written(thread, ObjectType::Thread)?;
        let scap = self.written(space, ObjectType::AddressSpace)?;
        if !has(scap.rights, Rights::READ) {
            return Err(Error::NoRights.into());
        }
        self.set_own(tcap.object, thread::SPACE, space, scap)
    }

    /// `Thread.SetRoot`: from now on the slot addresses the thread
    /// gives start from this CNode. Needs the write right on the
    /// thread, and the read, write and owner's rights on the CNode
    /// capability: a thread reaches every slot of its root CNode for
    /// every purpose. The thread gets a child copy of the capability,
    /// without the owner's right, in place of any earlier one.
    ///
    /// If the earlier one is the last capability to its CNode, or what
    /// is left of one being destroyed, this call only destroys that
    /// CNode, a unit of `budget` a step, and answers `Preempted` also
    /// when the last step is done; the call made again sets the root.
    /// So no call here is refused after it has changed something.
    ///
    /// # Errors
    /// As [`Kernel::set_space`].
    pub fn set_root(
        &mut self,
        thread: SlotName,
        cnode: SlotName,
        budget: u32,
    ) -> Result<Progress, Stop> {
        let tcap = self.written(thread, ObjectType::Thread)?;
        let ccap = self.written(cnode, ObjectType::CNode)?;
        let all = Rights::READ.union(Rights::WRITE).union(Rights::REVOKE);
        if !has(ccap.rights, all) {
            return Err(Error::NoRights.into());
        }
        let t = tcap.object;
        let own = SlotAt::in_thread(&self.mem, t, thread::ROOT)?;
        if self.slot_stays(own)? {
            self.cancel_wait(t, Error::Cancelled)?;
            return match self.remove_slot(own, &mut Budget(budget)) {
                Ok(()) | Err(Halt::Preempted) => Ok(Progress::Preempted),
                Err(stop) => finish(Err(stop)),
            };
        }
        self.set_own(t, thread::ROOT, cnode, ccap)?;
        Ok(Progress::Done)
    }

    /// `Thread.SetFaultEndpoint` (kernel spec §4.3a): from now on the
    /// thread's faults are reported at this endpoint; `None` for
    /// nowhere. Needs the write right on the thread and on the
    /// endpoint. The thread gets a child copy of the capability, to
    /// send with and with its badge, in place of any earlier one, so
    /// what runs in it needs no capability to its handler, and a
    /// revoke of the one the copy came from leaves its faults unheard
    /// (review finding C-F-5). A fault that waits to be heard through
    /// the earlier one is reported afresh; no other wait ends.
    ///
    /// If the earlier one is the last capability to an endpoint
    /// threads wait at, or what is left of one being destroyed, this
    /// call only wakes them, a unit of `budget` each, and answers
    /// `Preempted`, as [`Kernel::set_root`] does.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `RevokeInProgress` and `TooDeep` as for a copy.
    pub fn set_fault_endpoint(
        &mut self,
        thread: SlotName,
        endpoint: Option<SlotName>,
        budget: u32,
    ) -> Result<Progress, Stop> {
        let t = self.written(thread, ObjectType::Thread)?.object;
        let from = match endpoint {
            Some(name) => Some((name, self.written(name, ObjectType::Endpoint)?)),
            None => None,
        };
        let own = SlotAt::in_thread(&self.mem, t, thread::FAULT)?;
        if self.slot_stays(own)? {
            return match self.remove_slot(own, &mut Budget(budget)) {
                Ok(()) | Err(Halt::Preempted) => Ok(Progress::Preempted),
                Err(stop) => finish(Err(stop)),
            };
        }
        match from {
            Some((name, cap)) => self.set_own(t, thread::FAULT, name, cap)?,
            None if own.is_empty(&self.mem)? => {}
            None => self.clear_leaf(own, LEAF_ROUNDS)?,
        }
        Ok(Progress::Done)
    }

    /// `Thread.BindNotification` (kernel spec §6.3a): from now on,
    /// while the thread waits to receive at an endpoint it also has
    /// the waiter's place at this notification, and a signal there
    /// ends the receive; `None` for none. Needs the write right on
    /// the thread and the read right on the notification. The thread
    /// gets a child copy of the capability, to take bits with, in
    /// place of any earlier one, so what runs in it needs none. A
    /// receive the thread waits in listens to no notification from
    /// this call on: the place it had is free, in this one step, and
    /// the receive goes on.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `RevokeInProgress` and `TooDeep` as for a copy.
    pub fn bind_notification(
        &mut self,
        thread: SlotName,
        notification: Option<SlotName>,
    ) -> Result<(), Stop> {
        let t = self.written(thread, ObjectType::Thread)?.object;
        if let Some(name) = notification {
            let cap = self.held(name, ObjectType::Notification, Rights::READ)?;
            return self.set_own(t, thread::BOUND, name, cap);
        }
        self.stop_listening(t)?;
        let own = SlotAt::in_thread(&self.mem, t, thread::BOUND)?;
        if !own.is_empty(&self.mem)? {
            self.clear_leaf(own, LEAF_ROUNDS)?;
        }
        Ok(())
    }

    /// The endpoint capability the thread's faults are reported
    /// through, with its badge, if there is one that is not being
    /// destroyed.
    ///
    /// # Errors
    /// `Corrupt` if `thread` is not a thread's header; `NoMemory`.
    pub(crate) fn fault_cap(&self, t: Header) -> Result<Option<(u64, CapWord)>, Fault> {
        let own = SlotAt::in_thread(&self.mem, t, thread::FAULT)?;
        match self.cap(own)?.filter(|c| !c.zombie) {
            Some(cap) => Ok(Some((own.badge(&self.mem)?, cap))),
            None => Ok(None),
        }
    }

    /// `Thread.SetIPCBuffer` (kernel spec §6.1.3): the frame is the
    /// thread's message buffer from now on. Needs the write right on
    /// the thread, and the read and write rights on the frame. The
    /// thread gets a child copy of the capability, without the
    /// owner's right, in place of any earlier one. While it is set
    /// the kernel may write the frame, which counts as a mapping to
    /// write: the frame is not sealed and not run.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `NoRights`; `WrongKind` for
    /// anything but a frame of the smallest size that is ordinary
    /// memory; `Sealed`, and `MappingConflict` for a frame mapped to
    /// run; `Busy` while a mapping to run that was removed may still
    /// be in use; `RevokeInProgress` and `TooDeep` as for a copy.
    pub fn set_buffer(&mut self, thread: SlotName, frame: SlotName) -> Result<(), Stop> {
        // A mapping to run that was removed counts until every core
        // has forgotten it (kernel spec §5.5 rule 4), and that is said
        // before anything else is looked at, as for a mapping.
        let lingering = match self.validate(frame) {
            Ok(fs) => self.cap(fs)?.filter(|c| !c.zombie),
            Err(Stop::Refused(_)) => None,
            Err(fault) => return Err(fault),
        };
        if let Some(c) = lingering.filter(|c| c.kind == ObjectType::Frame) {
            if self.lingers(&c, Access::Exec)? {
                return Err(Error::Busy.into());
            }
        }
        let tcap = self.written(thread, ObjectType::Thread)?;
        let fcap = self.written(frame, ObjectType::Frame)?;
        if !has(fcap.rights, Rights::READ) {
            return Err(Error::NoRights.into());
        }
        let f = fcap.object;
        // A device's memory has no header of its own; the page the
        // kernel publishes is read and nothing else.
        if fcap.device.is_some()
            || f.is_published(&self.mem)?
            || f.bits(&self.mem)? != columen_abi::MIN_FRAME_BITS
        {
            return Err(Error::WrongKind.into());
        }
        if f.is_sealed(&self.mem)? {
            return Err(Error::Sealed.into());
        }
        if f.executors(&self.mem)? != 0 {
            return Err(Error::MappingConflict.into());
        }
        if f.cpu_writers(&self.mem)? == u32::MAX {
            return Err(Error::NoMemory.into());
        }
        self.set_own(tcap.object, thread::BUFFER, frame, fcap)?;
        // Read now: if this frame was the buffer already, the earlier
        // copy has been counted out.
        let now = f
            .cpu_writers(&self.mem)?
            .checked_add(1)
            .ok_or(Fault::Corrupt(f.at()))?;
        Ok(f.set_cpu_writers(&mut self.mem, now)?)
    }

    /// The frame that is the thread's message buffer, if it has one.
    ///
    /// # Errors
    /// `Corrupt` if `thread` is not a thread's header; `NoMemory`.
    pub fn thread_buffer(&self, thread: Header) -> Result<Option<Header>, Fault> {
        let at = SlotAt::in_thread(&self.mem, thread, thread::BUFFER)?;
        Ok(self.cap(at)?.map(|c| c.object))
    }

    /// One word of the thread's message buffer, read once: `None` for
    /// a thread with no buffer. What a trap needs of what the thread
    /// wrote there (kernel spec §6.1.3); the kernel keeps what it
    /// read and does not look again.
    ///
    /// # Errors
    /// `Corrupt` if `thread` is not a thread's header or `word` is
    /// beyond a frame of the smallest size; `NoMemory`.
    pub fn buffer_word(&self, thread: Header, word: u16) -> Result<Option<u64>, Fault> {
        let Some(frame) = self.thread_buffer(thread)? else {
            return Ok(None);
        };
        let words = u64::from(columen_abi::buffer::WORDS);
        let word = within(u64::from(word), words).ok_or(Fault::Corrupt(thread.at()))?;
        let at = frame
            .body(&self.mem)?
            .word(word)
            .ok_or(Fault::Corrupt(frame.at()))?;
        self.mem.load(at).map(Some)
    }

    /// One word written into the thread's message buffer: an answer
    /// that has more words than the registers carry, for the thread
    /// that made the call. `false` for a thread with no buffer, and
    /// nothing is written.
    ///
    /// # Errors
    /// As [`Kernel::buffer_word`].
    pub fn buffer_store(&mut self, thread: Header, word: u16, value: u64) -> Result<bool, Fault> {
        let Some(frame) = self.thread_buffer(thread)? else {
            return Ok(false);
        };
        let words = u64::from(columen_abi::buffer::WORDS);
        let word = within(u64::from(word), words).ok_or(Fault::Corrupt(thread.at()))?;
        let at = frame
            .body(&self.mem)?
            .word(word)
            .ok_or(Fault::Corrupt(frame.at()))?;
        self.mem.store(at, value)?;
        Ok(true)
    }

    /// `Thread.BindSchedContext`. Needs the write right on both; each
    /// is bound to at most one of the other.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`,
    /// `AlreadyMapped` if either is bound.
    pub fn bind_sched(&mut self, thread: SlotName, sched: SlotName) -> Result<(), Stop> {
        let t = self.written(thread, ObjectType::Thread)?.object;
        let s = self.written(sched, ObjectType::SchedContext)?.object;
        if t.sched(&self.mem, self.keys)?.is_some()
            || s.sched(&self.mem, self.keys)?.is_some()
            || s.lent(&self.mem, self.keys)?.is_some()
            || s.reserve(&self.mem, self.keys)?.is_some()
            || self.rests(s)?
            || self.has_lent(t)?
        {
            return Err(Error::AlreadyMapped.into());
        }
        t.set_sched(&mut self.mem, Some(s))?;
        s.set_sched(&mut self.mem, Some(t))?;
        self.ranks(t)?;
        self.first_again(t)?;
        self.requeue(t)?;
        Ok(())
    }

    /// `SchedContext.Unbind`: take it from its thread, which stops
    /// running and gives up its revoke. Needs the write right.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`, `NotMapped`
    /// if it is bound to no thread.
    pub fn unbind_sched(&mut self, sched: SlotName) -> Result<(), Stop> {
        let s = self.written(sched, ObjectType::SchedContext)?.object;
        // A reserve stops being one, and is taken from its thread if
        // the thread runs on it.
        if let Some(t) = s.reserve(&self.mem, self.keys)? {
            return self.clear_reserve(t);
        }
        // A second is nobody's; a first is taken whichever of the two
        // is current.
        let at = match s.second(&self.mem, self.keys)? {
            Some(_) if !self.sched_flag(s, sched::FIRST)? => {
                return Err(Error::NotMapped.into());
            }
            Some(other) if self.rests(s)? => other,
            _ => s,
        };
        if at.sched(&self.mem, self.keys)?.is_none() && at.lent(&self.mem, self.keys)?.is_none() {
            return Err(Error::NotMapped.into());
        }
        self.detach_thread(s, LEAF_ROUNDS)?;
        Ok(())
    }

    /// `SchedControl.Configure`: put time in a SchedContext, or take
    /// it out. Needs the SchedControl capability with the write right,
    /// and the write right on the SchedContext. A thread whose time is
    /// taken gives up its revoke.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn configure_sched(
        &mut self,
        control: SlotName,
        sched: SlotName,
        time: bool,
    ) -> Result<(), Stop> {
        self.written(control, ObjectType::SchedControl)?;
        let s = self.written(sched, ObjectType::SchedContext)?.object;
        self.time_stays(s, time)?;
        self.pair_stays(s, time, None)?;
        let was = self.endless_of(s)?;
        self.sched_time(s, time)?;
        Ok(self.endless_moved(s, was)?)
    }
    /// A SchedContext that is a thread's reserve keeps time in it:
    /// whoever would take that time takes the reserve, with
    /// `SchedContext.Unbind` (review finding C-L-16).
    pub(crate) fn time_stays(&self, s: Header, time: bool) -> Result<(), Stop> {
        if !time && s.reserve(&self.mem, self.keys)?.is_some() {
            return Err(Error::AlreadyBound.into());
        }
        Ok(())
    }

    /// Time without an end in the SchedContext, or none, and its
    /// thread to where that puts it. The count of such contexts on
    /// each core is the caller's to keep.
    pub(crate) fn sched_time(&mut self, s: Header, time: bool) -> Result<(), Stop> {
        if !time {
            if let Some(t) = s.sched(&self.mem, self.keys)? {
                self.give_up(t)?;
            }
        }
        // Time without an end, or none: no budget, no period, and
        // on no timer.
        self.unslice(s)?;
        self.set_time_owes(s, 0)?;
        s.set_time(&mut self.mem, time)?;
        if let Some(t) = s.sched(&self.mem, self.keys)? {
            self.requeue(t)?;
        }
        // Whoever was held goes on on this one.
        if let Some(other) = s.second(&self.mem, self.keys)? {
            if self.rests(s)? {
                self.go_on(other)?;
            }
        }
        Ok(())
    }

    /// `Thread.Resume`. Needs the write right.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn resume(&mut self, thread: SlotName) -> Result<(), Stop> {
        let t = self.written(thread, ObjectType::Thread)?.object;
        t.set_started(&mut self.mem, true)?;
        self.requeue(t)?;
        Ok(())
    }

    /// `Thread.Suspend`: the thread stops, gives up its revoke and
    /// leaves what it waits in.
    /// Needs the write right.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn suspend(&mut self, thread: SlotName) -> Result<(), Stop> {
        let t = self.written(thread, ObjectType::Thread)?.object;
        self.give_up(t)?;
        // Stopped first: a thread whose wait ends while it is still
        // started would join its core's queue for the length of this
        // call, and an idle core would be told of a thread that is
        // not there.
        t.set_started(&mut self.mem, false)?;
        self.cancel_wait(t, Error::Cancelled)?;
        self.requeue(t)?;
        Ok(())
    }

    /// Whether the thread can be chosen to run: it has a capability to
    /// it, has been resumed, waits in nothing, and has a SchedContext
    /// with time.
    ///
    /// # Errors
    /// A `Fault` if a link does not verify.
    pub fn can_run(&self, thread: Header) -> Result<bool, Fault> {
        Ok(self.runs_on(thread)?.is_some())
    }

    /// The SchedContext the thread can run on now: that of one that
    /// [`Kernel::can_run`], and `None` for any other.
    pub(crate) fn runs_on(&self, thread: Header) -> Result<Option<Header>, Fault> {
        match self.in_time(thread)? {
            Some(s) if !self.spent(s)? => Ok(Some(s)),
            _ => Ok(None),
        }
    }

    /// Whether the thread can run now or will when its budget is
    /// filled: [`Kernel::can_run`] but for a budget of which nothing
    /// is left.
    ///
    /// # Errors
    /// A `Fault` if a link does not verify.
    pub fn runs_in_time(&self, thread: Header) -> Result<bool, Fault> {
        Ok(self.in_time(thread)?.is_some())
    }

    fn in_time(&self, thread: Header) -> Result<Option<Header>, Fault> {
        if thread.kind(&self.mem)? != ObjectType::Thread
            || thread.caps(&self.mem)? == 0
            || thread.is_dying(&self.mem)?
            || !thread.is_started(&self.mem)?
            || thread.wait(&self.mem, self.keys)?.is_some()
        {
            return Ok(None);
        }
        match thread.sched(&self.mem, self.keys)? {
            Some(s) if s.has_time(&self.mem)? => Ok(Some(s)),
            _ => Ok(None),
        }
    }

    /// The address space the thread runs in: the one its own
    /// capability names.
    ///
    /// # Errors
    /// A `Fault` if the slot does not verify.
    pub fn thread_space(&self, thread: Header) -> Result<Option<Header>, Fault> {
        if thread.kind(&self.mem)? != ObjectType::Thread {
            return Ok(None);
        }
        let at = SlotAt::in_thread(&self.mem, thread, thread::SPACE)?;
        Ok(self.cap(at)?.map(|c| c.object))
    }

    /// One of a thread's own slots, for whoever checks the kernel's
    /// memory from outside: 0 the kernel's own, 1 its address space,
    /// 2 its root CNode. No call takes what this returns.
    ///
    /// # Errors
    /// `Corrupt` if `thread` is not a thread or has no such slot.
    pub fn thread_slot(&self, thread: Header, index: u32) -> Result<SlotAt, Fault> {
        if index == columen_abi::PARK_INDEX {
            return self.park_slot(thread);
        }
        SlotAt::in_thread(&self.mem, thread, index)
    }

    /// One of an interrupt handler's own slots, for whoever checks
    /// the kernel's memory from outside: 0 the kernel's own, 1 its
    /// device's capability, 2 its notification's. No call takes what
    /// this returns.
    ///
    /// # Errors
    /// `Corrupt` if `handler` is not a handler or has no such slot.
    pub fn handler_slot(&self, handler: Header, index: u32) -> Result<SlotAt, Fault> {
        if index == columen_abi::PARK_INDEX {
            return self.park_slot(handler);
        }
        SlotAt::in_handler(&self.mem, handler, index)
    }

    /// The root CNode of the thread: the one its own capability names.
    ///
    /// # Errors
    /// A `Fault` if the slot does not verify.
    pub fn thread_root(&self, thread: Header) -> Result<Option<Header>, Fault> {
        if thread.kind(&self.mem)? != ObjectType::Thread || thread.is_dying(&self.mem)? {
            return Ok(None);
        }
        let at = SlotAt::in_thread(&self.mem, thread, thread::ROOT)?;
        Ok(self.cap(at)?.filter(|c| !c.zombie).map(|c| c.object))
    }

    /// Not a call: what the kernel does when a thread with no address
    /// space is next about to run. It has nowhere to return to, so it
    /// is stopped.
    ///
    /// # Errors
    /// `WrongKind` if `thread` is not a thread, `BadArgument` if it has
    /// an address space.
    pub fn fault(&mut self, thread: Header) -> Result<(), Stop> {
        if thread.kind(&self.mem)? != ObjectType::Thread {
            return Err(Error::WrongKind.into());
        }
        if self.thread_space(thread)?.is_some() {
            return Err(Error::BadArgument.into());
        }
        // It has no revoke to give up: that went with its address
        // space.
        thread.set_started(&mut self.mem, false)?;
        self.requeue(thread)?;
        Ok(())
    }

    /// `Revoke` as the call of a thread. The revoke belongs to `caller`
    /// until it is over; one that `caller` had in progress on another
    /// slot is given up, and one that another thread had in progress
    /// on this slot becomes the caller's if this call removed
    /// something.
    ///
    /// # Errors
    /// `NotConfigured` if `caller` is not a thread that can run in an
    /// address space. Otherwise as [`Kernel::revoke`], and then nothing
    /// changed.
    pub fn revoke_as(
        &mut self,
        caller: Header,
        slot: SlotName,
        budget: u32,
    ) -> Result<Progress, Stop> {
        if !self.can_run(caller)? || self.thread_space(caller)?.is_none() {
            return Err(Error::NotConfigured.into());
        }
        let (raw, born) = (caller.at().raw(), caller.born(&self.mem)?);
        let at = self.validate(slot)?;
        let begun = self.cap(at)?.is_some_and(|c| c.revoking);
        // Count what this call empties, and stop counting before
        // anything else, a refusal included.
        self.emptied = Some(0);
        let answer = self.revoke(slot, budget);
        let worked = self.emptied.take().is_some_and(|n| n != 0);
        let progress = answer?;
        // The revoke may have removed the caller itself, or its time.
        let me = Header::lookup(&self.mem, self.keys, raw, born)?;
        // A thread has at most one: the earlier one is given up.
        if let Some(t) = me {
            if let Some(old) = t.revoking(&self.mem, self.keys)?.filter(|o| *o != at) {
                self.end_revoke(old)?;
            }
        }
        // And it may have removed the slot, or finished.
        if !self.cap(at)?.is_some_and(|c| c.revoking && !c.zombie) {
            return Ok(progress);
        }
        let fit = match me {
            Some(t) => self.can_run(t)? && self.thread_space(t)?.is_some(),
            None => false,
        };
        let Some(t) = me.filter(|_| fit) else {
            self.end_revoke(at)?;
            return Ok(progress);
        };
        let revoker = at.revoker(&self.mem, self.keys)?;
        // A call that does no work takes nothing over, or a thread
        // could take a revoke only to drop it.
        if begun && !worked && revoker != Some(t) {
            return Ok(progress);
        }
        if let Some(other) = revoker.filter(|o| *o != t) {
            other.set_revoking_slot(&mut self.mem, None)?;
        }
        at.set_revoker(&mut self.mem, Some(t))?;
        t.set_revoking_slot(&mut self.mem, Some(at))?;
        Ok(progress)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]
mod tests {
    use crate::check::Keys;
    use crate::handle::{Header, SlotAt};
    use crate::kernel::{Boot, Kernel, Progress, SlotName, Stop};
    use crate::layout::thread;
    use crate::mem::{ArrayMem, Fault, Mem, Phys};
    use columen_abi::{Error, ObjectType, Rights};

    const BASE: u64 = 0x10_0000;
    const KEYS: Keys = Keys::new(0x1357_9bdf_0246_8ace, 0x0f1e_2d3c_4b5a_6978);
    type M = ArrayMem<4400>;

    struct World {
        k: Kernel<M>,
        root: Header,
        t1: Header,
        t2: Header,
        sched: Header,
    }

    const T1: u32 = 3;
    const SCHED: u32 = 5;
    const SPACE: u32 = 6;
    const T2: u32 = 7;

    impl World {
        fn name(&self, index: u32) -> SlotName {
            SlotName {
                cnode: self.root,
                index,
            }
        }

        fn object(&self, index: u32) -> Header {
            let at = self.k.slot(self.name(index)).unwrap();
            self.k.cap(at).unwrap().unwrap().object
        }
    }

    /// Two threads, a SchedContext with time bound to the first, and an
    /// address space the first runs in.
    fn world() -> World {
        let at = |offset: u64| Phys::new(BASE + offset).unwrap();
        let boot = Boot {
            root_header: at(0x8800),
            root_body: at(0x8000),
            root_slot_bits: 4,
            untyped_header: at(0x8840),
            untyped_base: at(0),
            untyped_bits: 15,
            controls: None,
            sched_control: Some(at(0x8880)),
            devices: &[],
            cores: None,
            kernel_half: None,
            irq_control: None,
            io_ports: None,
            published: None,
            groups: None,
            owned: &[],
            more: &[],
        };
        let control = boot.sched_control_index();
        let (k, root) = Kernel::boot(M::new(at(0), 0x5a5a_5a5a_5a5a_5a5a), KEYS, boot).unwrap();
        let mut w = World {
            k,
            root,
            t1: root,
            t2: root,
            sched: root,
        };
        let untyped = w.name(crate::kernel::BOOT_UNTYPED_INDEX);
        for (kind, index) in [
            (ObjectType::Thread, T1),
            (ObjectType::Thread, T2),
            (ObjectType::SchedContext, SCHED),
            (ObjectType::AddressSpace, SPACE),
        ] {
            let dst = w.name(index);
            w.k.retype(untyped, kind, 0, &[dst]).unwrap();
        }
        w.t1 = w.object(T1);
        w.t2 = w.object(T2);
        w.sched = w.object(SCHED);
        let (t1, sched, space) = (w.name(T1), w.name(SCHED), w.name(SPACE));
        w.k.set_space(t1, space).unwrap();
        w.k.bind_sched(t1, sched).unwrap();
        w.k.configure_sched(w.name(control), sched, true).unwrap();
        w.k.resume(t1).unwrap();
        assert_eq!(w.k.can_run(w.t1), Ok(true));
        w
    }

    /// The kernel's half of a top table is copied from words that no
    /// user can come to write: boot refuses them inside the memory the
    /// system is made from and inside a device's.
    #[test]
    fn boot_refuses_a_kernel_half_that_a_user_could_reach() {
        use crate::kernel::DeviceMemory;
        let at = |offset: u64| Phys::new(BASE + offset).unwrap();
        let far = 1u64 << 40;
        let devices = [DeviceMemory {
            header: at(0x88c0),
            base: Phys::new(far).unwrap(),
            bits: 14,
        }];
        let boot = |half: u64| {
            let b = Boot {
                root_header: at(0x8800),
                root_body: at(0x8000),
                root_slot_bits: 4,
                untyped_header: at(0x8840),
                untyped_base: at(0),
                untyped_bits: 15,
                controls: None,
                sched_control: None,
                devices: &devices,
                cores: None,
                kernel_half: Some(Phys::new(half).unwrap()),
                irq_control: None,
                io_ports: None,
                published: None,
                groups: None,
                owned: &[],
                more: &[],
            };
            Kernel::boot(M::new(at(0), 0), KEYS, b).is_ok()
        };
        assert!(boot(BASE + 0x9000));
        // Wholly inside, and with only its end or its start inside.
        assert!(!boot(BASE + 0x1000));
        assert!(!boot(BASE + 0x8000 - 8));
        assert!(!boot(far + 0x1000));
        assert!(!boot(far - 0x800 + 8));
        assert!(!boot(far + 0x4000 - 8));
        assert!(boot(far + 0x4000));
        assert!(boot(far - 0x800));
    }

    /// The memory a system is made from comes in several ranges: each
    /// further one is an untyped object like the first, in the slots
    /// after the first's. Boot refuses one of no size, one not at a
    /// multiple of its size, one that is anything else too, and more
    /// of them than the root CNode has slots for before those given
    /// out from its end (review finding C-H1-1).
    #[test]
    fn boot_takes_memory_in_several_ranges_and_refuses_what_overlaps() {
        use crate::kernel::{DeviceMemory, MoreMemory, Owned};
        let at = |offset: u64| Phys::new(BASE + offset).unwrap();
        let far = 1u64 << 40;
        let regions = [
            DeviceMemory {
                header: at(0x88c0),
                base: Phys::new(far).unwrap(),
                bits: 14,
            },
            DeviceMemory {
                header: at(0x8980),
                base: Phys::new(2 * far).unwrap(),
                bits: 14,
            },
        ];
        let owned = [Owned {
            base: at(0xb000),
            bytes: 0x100,
        }];
        let boot_with = |more: &[MoreMemory], devices: usize, controls: bool| {
            let b = Boot {
                root_header: at(0x8800),
                root_body: at(0x8000),
                root_slot_bits: 4,
                untyped_header: at(0x8840),
                untyped_base: at(0),
                untyped_bits: 15,
                controls: controls.then(|| [at(0x8900), at(0x8940)]),
                sched_control: controls.then(|| at(0x8880)),
                devices: regions.get(..devices).unwrap_or(&[]),
                cores: None,
                kernel_half: Some(at(0x9000)),
                irq_control: None,
                io_ports: None,
                published: None,
                groups: None,
                owned: &owned,
                more,
            };
            let indexes = [b.memory_index_of(0), b.memory_index_of(1)];
            Kernel::boot(ArrayMem::<8192>::new(at(0), 0), KEYS, b)
                .map(|(k, root)| (k, root, indexes))
        };
        let boot = |more: &[MoreMemory], devices: usize| boot_with(more, devices, true);
        let range = |header: u64, base: u64, bits| MoreMemory {
            header: at(header),
            base: at(base),
            bits,
        };
        // Two further ranges: each an untyped object of ordinary
        // memory with nothing made from it, its one capability where
        // the loader is told it is.
        let two = [range(0x89c0, 0xc000, 14), range(0x8a00, 0xa000, 12)];
        let (k, root, indexes) = boot(&two, 1).unwrap();
        assert_eq!(
            indexes,
            [crate::BOOT_UNTYPED_INDEX + 1, crate::BOOT_UNTYPED_INDEX + 2]
        );
        for (m, index) in two.iter().zip(indexes) {
            let slot = k.slot(SlotName { cnode: root, index }).unwrap();
            let cap = k.cap(slot).unwrap().unwrap();
            assert_eq!(cap.kind, ObjectType::Untyped);
            assert_eq!(cap.rights, Rights::ALL);
            assert_eq!(cap.object.at(), m.header);
            assert_eq!(cap.object.body(k.mem()), Ok(m.base));
            assert_eq!(cap.object.bits(k.mem()), Ok(m.bits));
            assert_eq!(cap.object.is_device(k.mem()), Ok(false));
            assert_eq!(cap.object.watermark(k.mem()), Ok(0));
            assert_eq!(cap.object.caps(k.mem()), Ok(1));
        }
        let ok = |more: &[MoreMemory]| boot(more, 1).is_ok();
        assert!(ok(&[range(0x89c0, 0xc000, 14)]));
        // A size out of range, and a base that is no multiple of it.
        assert!(!ok(&[range(0x89c0, 0xc000, 3)]));
        assert!(!ok(&[range(0x89c0, 0xc000, 64)]));
        assert!(!ok(&[range(0x89c0, 0xc000, 41)]));
        assert!(!ok(&[range(0x89c0, 0xc800, 12)]));
        assert!(ok(&[range(0x89c0, 0xc800, 11)]));
        // Over the first range, the root CNode, a header made at boot,
        // the kernel's half, what the kernel owns, its own header,
        // another further range, by one word or whole.
        for (base, bits) in [
            (0, 15),
            (0x7000, 12),
            (0x8000, 11),
            (0x8800, 6),
            (0x8840, 6),
            (0x8880, 6),
            (0x88c0, 6),
            (0x8900, 6),
            (0x8940, 6),
            (0x89c0, 6),
            (0x8800, 11),
            (0x9000, 11),
            (0x9000, 12),
            (0xb000, 8),
            (0xb000, 12),
            (0xb0c0, 6),
            (0x8000, 15),
        ] {
            assert!(!ok(&[range(0x89c0, base, bits)]), "{base:x} {bits}");
        }
        assert!(!ok(&[range(0x89c0, 0xc000, 14), range(0x8a00, 0xc000, 14)]));
        assert!(!ok(&[range(0x89c0, 0xc000, 14), range(0x8a00, 0xe000, 12)]));
        assert!(!ok(&[range(0x89c0, 0xc000, 13), range(0x8a00, 0xc000, 14)]));
        assert!(ok(&[range(0x89c0, 0xc000, 13), range(0x8a00, 0xe000, 13)]));
        // Its header: in a range, shared with another, or a header
        // made at boot.
        assert!(!ok(&[range(0xc040, 0xc000, 14)]));
        assert!(!ok(&[range(0x100, 0xc000, 14)]));
        assert!(!ok(&[range(0x8840, 0xc000, 14)]));
        assert!(!ok(&[range(0x89c0, 0xc000, 13), range(0x89c0, 0xe000, 13)]));
        assert!(!ok(&[range(0x89c0, 0xc000, 13), range(0xc000, 0xe000, 13)]));
        // A device's memory is not memory to make the system from.
        let device = MoreMemory {
            header: at(0x89c0),
            base: Phys::new(far).unwrap(),
            bits: 12,
        };
        assert!(boot(&[device], 1).is_err());
        // The root CNode has sixteen slots: four are given out from
        // the end, and five with a second range of device memory. The
        // further ranges end before them.
        let mut many = [range(0xd000, 0xc000, 6); 10];
        let mut offset = 0;
        for m in &mut many {
            *m = range(0xd000 + offset, 0xc000 + offset, 6);
            offset += 0x40;
        }
        assert!(boot(&many[..9], 0).is_ok());
        assert!(boot(&many[..9], 1).is_ok());
        assert!(boot(&many[..10], 1).is_err());
        assert!(boot(&many[..8], 2).is_ok());
        assert!(boot(&many[..9], 2).is_err());
        // The slots at the end are kept for what they are for, in a
        // system that has none of it too.
        assert!(boot_with(&many[..9], 0, false).is_ok());
        assert!(boot_with(&many[..10], 0, false).is_err());
        let (k, root, _) = boot(&many[..8], 2).unwrap();
        let full = (1..16)
            .filter(|index| {
                let slot = k
                    .slot(SlotName {
                        cnode: root,
                        index: *index,
                    })
                    .unwrap();
                k.cap(slot).unwrap().is_some()
            })
            .count();
        assert_eq!(full, 15);
    }

    /// What the kernel keeps for itself is apart from everything a
    /// capability can lead to and from the rest of its own: boot
    /// refuses an owned range, the cores' blocks or the words of the
    /// kernel's half over ordinary memory, a device's memory, a header
    /// made at boot, the root CNode or each other (review finding
    /// C-H0-1).
    #[test]
    fn boot_refuses_memory_of_the_kernels_that_is_anything_else_too() {
        use crate::cores::CoreMemory;
        use crate::kernel::{DeviceMemory, Owned};
        let at = |offset: u64| Phys::new(BASE + offset).unwrap();
        let far = 1u64 << 40;
        let devices = [DeviceMemory {
            header: at(0x88c0),
            base: Phys::new(far).unwrap(),
            bits: 14,
        }];
        let boot = |owned: &[Owned], cores: Option<u64>, half: Option<u64>| {
            let b = Boot {
                root_header: at(0x8800),
                root_body: at(0x8000),
                root_slot_bits: 4,
                untyped_header: at(0x8840),
                untyped_base: at(0),
                untyped_bits: 15,
                controls: Some([at(0x8900), at(0x8940)]),
                sched_control: Some(at(0x8880)),
                devices: &devices,
                cores: cores.map(|base| CoreMemory {
                    base: Phys::new(base).unwrap(),
                    cores: 2,
                    record_full: 2,
                    vectors: 2,
                }),
                kernel_half: half.map(|h| Phys::new(h).unwrap()),
                irq_control: None,
                io_ports: None,
                published: None,
                groups: None,
                owned,
                more: &[],
            };
            Kernel::boot(ArrayMem::<8192>::new(at(0), 0), KEYS, b).is_ok()
        };
        let own = |base: u64, bytes| Owned {
            base: Phys::new(base).unwrap(),
            bytes,
        };
        let blocks = CoreMemory {
            base: at(0xa000),
            cores: 2,
            record_full: 2,
            vectors: 2,
        }
        .words()
            * 8;
        let (cores, half) = (BASE + 0xa000, BASE + 0x9000);
        assert!(blocks <= 0x1000);
        assert!(boot(&[], Some(cores), Some(half)));
        assert!(boot(&[own(BASE + 0xb000, 0x1000)], Some(cores), Some(half)));
        // An owned range: of no length, past the end of all addresses,
        // and over each other thing, by its first or last word alone.
        assert!(!boot(&[own(BASE + 0xb000, 0)], Some(cores), Some(half)));
        assert!(!boot(&[own(BASE + 0xb000, u64::MAX)], None, None));
        for (thing, bytes) in [
            (BASE, 0x8000),
            (far, 0x4000),
            (BASE + 0x8000, 0x800),
            (BASE + 0x8800, 0x40),
            (BASE + 0x8840, 0x40),
            (BASE + 0x8880, 0x40),
            (BASE + 0x88c0, 0x40),
            (BASE + 0x8900, 0x40),
            (BASE + 0x8940, 0x40),
            (cores, blocks),
            (half, 0x800),
        ] {
            let end = thing + bytes;
            assert!(
                !boot(&[own(thing, 8)], Some(cores), Some(half)),
                "{thing:x}"
            );
            assert!(
                !boot(&[own(end - 8, 8)], Some(cores), Some(half)),
                "{thing:x}"
            );
            assert!(
                !boot(&[own(thing - 8, 16)], Some(cores), Some(half)),
                "{thing:x}"
            );
            assert!(
                !boot(
                    &[own(BASE + 0xb000, 8), own(thing, bytes)],
                    Some(cores),
                    Some(half)
                ),
                "{thing:x}"
            );
        }
        assert!(!boot(
            &[own(BASE + 0xb000, 0x100), own(BASE + 0xb0f8, 8)],
            Some(cores),
            Some(half)
        ));
        // The cores' blocks and the kernel's half over a device's
        // memory, a header, the root CNode, and each other.
        for thing in [
            far,
            far + 0x4000 - 8,
            BASE + 0x8840,
            BASE + 0x8000,
            BASE + 0x8940,
        ] {
            let low = thing & !0xfff;
            assert!(!boot(&[], Some(low), Some(half)), "{thing:x}");
            assert!(!boot(&[], Some(cores), Some(low)), "{thing:x}");
        }
        assert!(!boot(&[], Some(cores), Some(cores + blocks - 8)));
        assert!(!boot(&[], Some(half + 0x800 - 8), Some(half)));
    }

    /// Device memory is a list of regions or it is not handed out:
    /// each a size the kernel makes untyped objects of, at a multiple
    /// of it, apart from the others and from ordinary memory, with a
    /// slot of the root CNode for its capability.
    #[test]
    fn boot_takes_device_memory_only_as_whole_regions_that_are_apart() {
        use crate::kernel::DeviceMemory;
        let at = |offset: u64| Phys::new(BASE + offset).unwrap();
        let device = |n: u64, base: u64, bits| DeviceMemory {
            header: at(0x88c0 + n * 0x40),
            base: Phys::new(base).unwrap(),
            bits,
        };
        let boot = |root_slot_bits, devices: &[DeviceMemory]| {
            let b = Boot {
                root_header: at(0x8800),
                root_body: at(0x8000),
                root_slot_bits,
                untyped_header: at(0x8840),
                untyped_base: at(0),
                untyped_bits: 15,
                controls: None,
                sched_control: None,
                devices,
                cores: None,
                kernel_half: None,
                irq_control: None,
                io_ports: None,
                published: None,
                groups: None,
                owned: &[],
                more: &[],
            };
            let indexes = [b.device_index_of(0), b.device_index_of(1)];
            Kernel::boot(M::new(at(0), 0x5a5a_5a5a_5a5a_5a5a), KEYS, b)
                .map(|(k, root)| (k, root, indexes))
        };
        let far = 1u64 << 40;
        let good = device(0, far, 14);
        for (slots, d) in [
            (4, &[device(0, far + 0x1000, 14)][..]),
            (
                4,
                &[device(0, far, crate::kernel::MIN_UNTYPED_BITS - 1)][..],
            ),
            (4, &[device(0, 0, crate::kernel::MAX_UNTYPED_BITS + 1)][..]),
            // Four slots: the one for device memory would be the
            // root CNode's own.
            (2, &[good][..]),
            // Over the memory the system is made from.
            (4, &[device(0, BASE, 12)][..]),
            // Two that share memory, wholly or in part; two with one
            // header.
            (4, &[good, device(1, far, 14)][..]),
            (4, &[good, device(1, far + 0x2000, 13)][..]),
            (4, &[device(1, far, 12), device(1, far + 0x4000, 12)][..]),
            // Eight slots: the second would take the boot untyped
            // object's.
            (
                3,
                &[
                    good,
                    device(1, far + 0x4000, 12),
                    device(2, far + 0x8000, 12),
                ][..],
            ),
        ] {
            assert!(
                matches!(boot(slots, d), Err(Fault::BadAddress(_))),
                "{d:?} in {slots}"
            );
        }
        let second = device(1, far + 0x4000, 12);
        let (k, root, indexes) = boot(4, &[good, second]).unwrap();
        assert_eq!(indexes, [13, 11]);
        for (index, d) in indexes.into_iter().zip([good, second]) {
            let s = k.slot(SlotName { cnode: root, index }).unwrap();
            let cap = k.cap(s).unwrap().unwrap();
            assert_eq!((cap.kind, cap.rights), (ObjectType::Untyped, Rights::ALL));
            assert_eq!(cap.device, None);
            let m = k.mem();
            assert_eq!(cap.object.is_device(m), Ok(true));
            assert_eq!(cap.object.body(m), Ok(d.base));
            assert_eq!(
                (cap.object.bits(m), cap.object.caps(m)),
                (Ok(d.bits), Ok(1))
            );
        }
    }

    #[test]
    fn a_thread_and_its_sched_context_are_believed_only_if_both_say_so() {
        let mut w = world();
        let (t1, t2, sched) = (w.t1, w.t2, w.sched);
        assert_eq!(t1.sched(&w.k.mem, KEYS), Ok(Some(sched)));
        assert_eq!(sched.sched(&w.k.mem, KEYS), Ok(Some(t1)));
        assert_eq!(t2.sched(&w.k.mem, KEYS), Ok(None));
        // One end rewritten: neither end is followed.
        sched.set_sched(&mut w.k.mem, Some(t2)).unwrap();
        assert_eq!(t1.sched(&w.k.mem, KEYS), Err(Fault::Corrupt(t1.at())));
        assert_eq!(sched.sched(&w.k.mem, KEYS), Err(Fault::Corrupt(sched.at())));
        assert_eq!(w.k.can_run(t1), Err(Fault::Corrupt(t1.at())));
        // Whether it was resumed is a word that is 0 or 1.
        let started = t1.body(&w.k.mem).unwrap().word(thread::STARTED).unwrap();
        assert_eq!(w.k.mem.load(started), Ok(1));
        w.k.mem.store(started, 2).unwrap();
        assert_eq!(t1.is_started(&w.k.mem), Err(Fault::Corrupt(t1.at())));
        w.k.mem.store(started, 1).unwrap();
        // The time is the SchedContext's own, and stays through that.
        sched.set_sched(&mut w.k.mem, Some(t1)).unwrap();
        assert_eq!(sched.has_time(&w.k.mem), Ok(true));
        assert_eq!(w.k.can_run(t1), Ok(true));
    }

    #[test]
    fn a_revoke_and_its_thread_are_believed_only_if_both_say_so() {
        let mut w = world();
        let (t1, t2) = (w.t1, w.t2);
        let target = w.name(SCHED);
        for index in [8, 9] {
            let dst = w.name(index);
            w.k.copy(target, dst, Rights::ALL).unwrap();
        }
        assert_eq!(w.k.revoke_as(t1, target, 1), Ok(Progress::Preempted));
        let at = w.k.slot(target).unwrap();
        assert_eq!(t1.revoking(&w.k.mem, KEYS), Ok(Some(at)));
        assert_eq!(at.revoker(&w.k.mem, KEYS), Ok(Some(t1)));
        // The slot names another thread: the first is not believed to
        // have this revoke, and ending the revoke finds the lie.
        at.set_revoker(&mut w.k.mem, Some(t2)).unwrap();
        assert_eq!(t1.revoking(&w.k.mem, KEYS), Err(Fault::Corrupt(t1.at())));
        assert_eq!(w.k.end_revoke(at), Err(Fault::Corrupt(at.at())));
        // Nothing was changed by the attempt. The thread's end cleared
        // alone is found the same way.
        at.set_revoker(&mut w.k.mem, Some(t1)).unwrap();
        assert_eq!(t1.revoking(&w.k.mem, KEYS), Ok(Some(at)));
        t1.set_revoking_slot(&mut w.k.mem, None).unwrap();
        assert_eq!(w.k.end_revoke(at), Err(Fault::Corrupt(at.at())));
        // Put right, the revoke ends at both ends.
        t1.set_revoking_slot(&mut w.k.mem, Some(at)).unwrap();
        assert_eq!(w.k.end_revoke(at), Ok(()));
        assert_eq!(t1.revoking(&w.k.mem, KEYS), Ok(None));
        assert_eq!(at.revoker(&w.k.mem, KEYS), Ok(None));
    }

    #[test]
    fn a_slot_is_a_threads_own_only_where_that_threads_slots_are() {
        let mut w = world();
        let t1 = w.t1;
        let own = SlotAt::in_thread(&w.k.mem, t1, thread::SPACE).unwrap();
        assert_eq!(own.holder(&w.k.mem, KEYS), Ok(Some(t1)));
        assert_eq!(w.k.thread_space(t1), Ok(Some(w.object(SPACE))));
        // A slot of a CNode that claims to be the thread's is not
        // believed: emptying it must not end anything of the thread's.
        let elsewhere = w.k.slot(w.name(SPACE)).unwrap();
        assert_eq!(elsewhere.holder(&w.k.mem, KEYS), Ok(None));
        elsewhere.set_holder(&mut w.k.mem, Some(t1)).unwrap();
        assert_eq!(
            elsewhere.holder(&w.k.mem, KEYS),
            Err(Fault::Corrupt(elsewhere.at()))
        );
        // The slots a thread has are a few, and the first is the
        // kernel's own.
        assert_eq!(t1.slots(&w.k.mem), Ok(thread::SLOTS));
        assert_eq!(SlotAt::holding(&w.k.mem, t1, 0), Ok(None));
        assert_eq!(SlotAt::holding(&w.k.mem, t1, thread::SLOTS), Ok(None));
        // A user's index is turned into a slot of a CNode and of
        // nothing else: a name with a thread where the CNode should be
        // is refused, and the one way from an index to a slot refuses
        // a thread by itself.
        assert_eq!(
            SlotAt::in_cnode(&w.k.mem, t1, thread::SPACE),
            Err(Fault::Corrupt(t1.at()))
        );
        for index in 0..=thread::SLOTS {
            let inside = SlotName { cnode: t1, index };
            assert_eq!(
                w.k.copy(inside, w.name(9), Rights::ALL),
                Err(Stop::Refused(Error::InvalidSlot))
            );
            assert_eq!(
                w.k.delete(inside, 9),
                Err(Stop::Refused(Error::InvalidSlot))
            );
        }
        assert_eq!(w.k.emptied, None, "nothing is counting between calls");
        assert_eq!(w.k.park_slot(t1).map(SlotAt::at), t1.body(&w.k.mem));
    }
}
