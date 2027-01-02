//! Interrupts for drivers (kernel spec §3.2; hardware layer design
//! §5e, H5-16).
//!
//! A device's interrupt reaches a driver as a signal to a
//! notification. An interrupt handler stands between: it is bound to
//! some entries of the interrupt table of the device's group, to a
//! core and to one of that core's vectors, which the kernel picks. It
//! is made with `IrqControl.IssueHandler` from memory and a
//! capability to the group's Device object, of which it keeps a child
//! copy in a slot of its own; `SetNotification` gives it, once, a
//! child copy of a notification's capability. Whoever revokes either
//! unbinds it, for good.
//!
//! The IrqControl capability is the right to take vectors of cores: a
//! core has only so many, and whoever holds a Device capability alone
//! must not be able to use them up.
//!
//! An arrival signals once; what arrives before `Ack` is counted, and
//! at [`MOST_UNANSWERED`] the handler's entries are switched off until
//! `Ack`. Every arrival takes the kernel's lock: there is no path
//! beside it, so that what a core's block says of a vector is read
//! and written under the lock alone.

use crate::cores::Hardware;
use crate::handle::{CapWord, Header, SlotAt};
use crate::kernel::{has, GroupSet, Kernel, SlotName, Stop, MAX_DEPTH};
use crate::layout::{core_block as cb, handler};
use crate::mem::{Fault, Mem, Phys};
use crate::notify::Signalled;
use crate::object::{Irq, IrqState};
use columen_abi::{Error, ObjectType, Rights};

/// The entries of a group's interrupt table.
pub const IRQ_ENTRIES: u8 = 64;
/// One index more, which is no entry of the table: "the IOMMU refused
/// an access of this group" (kernel spec §7.5). A handler for it is one
/// like any other, but that nothing arrives for it at a core: the
/// hardware layer reads the IOMMU's log and the kernel makes the
/// signal ([`Kernel::refused`]). So it has no vector, and its core is
/// given as nought.
pub const REFUSED: u8 = IRQ_ENTRIES;
/// The first index that means a line: `FIRST_LINE + n` is the `n`th of
/// the group's own wires to the interrupt controller, as the platform
/// description lists them ([`Kernel::give_lines`]; lines design, L-3).
/// No caller names a line of the machine's, so none can name one that
/// is not its device's.
///
/// A line stays up until the driver has seen to the device. So it has
/// one arrival for each `Ack`: the first switches it off, as a storm
/// does a message's entries, and `Ack` switches it on (L-4). It is off
/// when [`Hardware::irq_set`] returns, before the interrupt
/// controller is told that the interrupt is over (L-5).
pub const FIRST_LINE: u8 = 96;
/// The most lines a group has.
pub const MOST_LINES: u8 = 32;
const _: () = assert!(REFUSED < FIRST_LINE && FIRST_LINE + MOST_LINES == 128);
/// The vector of a handler that has none.
pub const NO_VECTOR: u8 = u8::MAX;
/// The most entries one handler is bound to.
pub const MOST_SPAN: u8 = 32;
/// How many arrivals after the one that signalled, with no `Ack`,
/// switch a handler's entries off.
pub const MOST_UNANSWERED: u8 = 3;

/// What became of an interrupt that arrived on a core.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arrived {
    /// The vector is no handler's: acknowledged to the interrupt
    /// controller and nothing else.
    Nobodys,
    /// The handler the vector was for is bound to it no longer, or has
    /// no notification: nothing else either.
    Unbound,
    /// Counted: an earlier arrival has yet to be acknowledged, or the
    /// entries are switched off and this one was on its way.
    Counted(Header),
    /// Counted, and the entries are switched off from now until `Ack`.
    Stormed(Header),
    /// The handler's notification was signalled.
    Delivered(Header, Signalled),
}

impl<M: Mem> Kernel<M> {
    /// The handler that is bound to the core's vector.
    fn bound_at(&self, core: u32, vector: u8) -> Result<Option<(Header, Irq)>, Fault> {
        let Some((at, born)) = self.vector_names(core, vector)? else {
            return Ok(None);
        };
        let Some(h) = Header::lookup(&self.mem, self.keys, at, born)? else {
            return Ok(None);
        };
        Ok(h.irq(&self.mem)?
            .filter(|i| u32::from(i.core) == core && i.vector == vector)
            .map(|i| (h, i)))
    }

    /// The platform description says that group `n` has `count` lines
    /// of its own. For the boot, once for a group that has any, before
    /// the first thread runs.
    ///
    /// # Errors
    /// A fault for a group the machine does not have, for none or more
    /// than [`MOST_LINES`], and if the group has lines already.
    pub fn give_lines(&mut self, n: u16, count: u8) -> Result<(), Fault> {
        let at = self
            .groups
            .and_then(|g| g.lines_of(n))
            .ok_or(Fault::BadAddress(0))?;
        if count == 0 || count > MOST_LINES || self.mem.load(at)? != 0 {
            return Err(Fault::Corrupt(at));
        }
        self.mem.store(at, u64::from(count))
    }

    /// Whether `index` is one of the group's lines.
    pub(crate) fn is_line(&self, group: u16, index: u8) -> Result<bool, Fault> {
        let (Some(n), Some(at)) = (
            index.checked_sub(FIRST_LINE),
            self.groups.and_then(|g| g.lines_of(group)),
        ) else {
            return Ok(false);
        };
        let count = self.mem.load(at)?;
        if count > u64::from(MOST_LINES) {
            return Err(Fault::Corrupt(at));
        }
        Ok(u64::from(n) < count)
    }

    /// The vector the next handler on `core` gets: the first from
    /// where the core's turn stands that no handler is bound to.
    fn free_vector(&self, core: u8) -> Result<u8, Stop> {
        let config = self.cores.ok_or(Error::BadArgument)?;
        if core >= config.cores {
            return Err(Error::BadArgument.into());
        }
        let block = self.block(u32::from(core))?;
        let turn = self.block_word(block, cb::VECTOR_TURN)?;
        for n in 0..config.vectors {
            let vector = turn
                .checked_add(u64::from(n))
                .and_then(|v| v.checked_rem(u64::from(config.vectors)))
                .and_then(|v| u8::try_from(v).ok())
                .ok_or(Fault::Corrupt(block))?;
            if self.bound_at(u32::from(core), vector)?.is_none() {
                return Ok(vector);
            }
        }
        Err(Error::NoVector.into())
    }

    /// The name of the handler for what the IOMMU refuses group `n`.
    pub(crate) fn hears(&self, n: u16) -> Result<Option<(u64, u64)>, Fault> {
        let Some(at) = self.groups.and_then(|g| g.hears_of(n)) else {
            return Ok(None);
        };
        let h = self.mem.load(at)?;
        let born = self
            .mem
            .load(at.word(1).ok_or(Fault::BadAddress(at.raw()))?)?;
        Ok((h != 0).then_some((h, born)))
    }

    fn set_hears(&mut self, n: u16, to: Option<Header>) -> Result<(), Fault> {
        let at = self
            .groups
            .and_then(|g| g.hears_of(n))
            .ok_or(Fault::BadAddress(0))?;
        let (h, born) = match to {
            Some(h) => (h.at().raw(), h.born(&self.mem)?),
            None => (0, 0),
        };
        self.mem.store(at, h)?;
        let second = at.word(1).ok_or(Fault::BadAddress(at.raw()))?;
        self.mem.store(second, born)
    }

    /// Whether a handler is bound to an entry of the group's table
    /// that `irq` would have. Every bound handler is the one some
    /// core's block names for a vector, so those are looked at.
    fn entries_taken(&self, irq: &Irq) -> Result<bool, Fault> {
        if irq.of_refusals() {
            return Ok(self.hears(irq.group)?.is_some());
        }
        let Some(config) = self.cores else {
            return Ok(false);
        };
        for core in 0..u32::from(config.cores) {
            for vector in 0..config.vectors {
                if let Some((_, has)) = self.bound_at(core, vector)? {
                    if has.meets(irq) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// `IrqControl.IssueHandler`: a handler for `count` entries from
    /// `index` of the interrupt table of the group whose Device
    /// capability is in `device`, made from `untyped` into the empty
    /// slot `dst`, with its interrupts arriving on `core`. Needs the
    /// write right on the control and on the device capability, and
    /// what `Retype` needs on the memory. The handler signals nothing
    /// until it is given a notification.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `BadArgument` for a span that is no power of two up to
    /// [`MOST_SPAN`], an index that is no multiple of it, a span
    /// beyond the table that is not one of the group's lines, or a core
    /// the machine does not have, and for [`REFUSED`] any count but one
    /// and any core but nought;
    /// `AlreadyBound` if a handler has one of the entries; `NoVector`
    /// if the core has none left; `RevokeInProgress` and `TooDeep` if
    /// the device's capability cannot be copied; `Busy` while the
    /// machine has yet to forget an earlier handler of the group or
    /// of the vector, or where the group stood; then as `retype`. A
    /// refused call changes nothing.
    pub fn issue_handler(
        &mut self,
        control: SlotName,
        untyped: SlotName,
        device: SlotName,
        (index, count): (u8, u8),
        core: u8,
        dst: SlotName,
    ) -> Result<(), Stop> {
        self.written(control, ObjectType::IrqControl)?;
        let vcap = self.written(device, ObjectType::Device)?;
        let group = self
            .groups
            .and_then(|g| g.group_of(vcap.object.at()))
            .ok_or(Fault::Corrupt(vcap.object.at()))?;
        let in_table = count.is_power_of_two()
            && count <= MOST_SPAN
            && index.checked_rem(count) == Some(0)
            && u16::from(index).saturating_add(u16::from(count)) <= u16::from(IRQ_ENTRIES);
        let line = count == 1 && self.is_line(group, index)?;
        if !in_table && !line && (index, count, core) != (REFUSED, 1, 0) {
            return Err(Error::BadArgument.into());
        }
        let mut irq = Irq {
            group,
            index,
            count,
            core,
            vector: 0,
        };
        if self.entries_taken(&irq)? {
            return Err(Error::AlreadyBound.into());
        }
        irq.vector = match irq.of_refusals() {
            true => NO_VECTOR,
            false => self.free_vector(core)?,
        };
        // The handler gets a copy of the device's capability.
        if self.blocked(vcap.object)? {
            return Err(Error::RevokeInProgress.into());
        }
        if self.depth(self.validate(device)?)? >= MAX_DEPTH {
            return Err(Error::TooDeep.into());
        }
        if vcap.object.caps(&self.mem)? == u32::MAX {
            return Err(Error::NoMemory.into());
        }
        // What the IOMMU has read of the group's table, and what is
        // on its way to the vector, is an earlier handler's until the
        // record that unbound it is retired; and the group stands
        // where the IOMMU was last told only when it has answered.
        if self.told_waits(group)? || self.irq_kept(&irq)? {
            return Err(Error::Busy.into());
        }
        self.make_small(untyped, ObjectType::IrqHandler, dst)?;
        // Commit. Nothing below is refused.
        let made = self.validate(dst).and_then(|at| Ok(self.cap(at)?));
        let h = match made {
            Ok(Some(cap)) if cap.kind == ObjectType::IrqHandler => cap.object,
            Ok(_) | Err(Stop::Refused(_)) => return Err(Fault::Corrupt(vcap.object.at()).into()),
            Err(fault) => return Err(fault),
        };
        let own = SlotAt::in_handler(&self.mem, h, handler::DEVICE)?;
        let mask = Rights::NONE;
        match self.derive_into(device, own, h, mask, None, None) {
            Ok(()) => {}
            Err(Stop::Refused(_)) => return Err(Fault::Corrupt(own.at()).into()),
            Err(fault) => return Err(fault),
        }
        h.set_irq(&mut self.mem, Some(irq))?;
        if irq.of_refusals() {
            self.set_hears(group, Some(h))?;
            return Ok(());
        }
        self.set_vector(u32::from(core), irq.vector, Some(h))?;
        let block = self.block(u32::from(core))?;
        let vectors = self.cores.map_or(0, |c| u64::from(c.vectors));
        let turn = u64::from(irq.vector)
            .checked_add(1)
            .and_then(|v| v.checked_rem(vectors))
            .ok_or(Fault::Corrupt(block))?;
        self.set_block_word(block, cb::VECTOR_TURN, turn)?;
        Ok(())
    }

    /// The handler in `name`, written, and what it is bound to.
    fn bound_handler(&self, name: SlotName) -> Result<(CapWord, Irq), Stop> {
        let hcap = self.written(name, ObjectType::IrqHandler)?;
        let irq = hcap.object.irq(&self.mem)?.ok_or(Error::NotMapped)?;
        Ok((hcap, irq))
    }

    /// Whether the handler has a notification to signal.
    fn delivers(&self, h: Header) -> Result<bool, Fault> {
        Ok(!SlotAt::in_handler(&self.mem, h, handler::NOTIFICATION)?.is_empty(&self.mem)?)
    }

    /// `IRQHandler.SetNotification`: arrivals signal this
    /// notification from now on, with the bits of the capability's
    /// badge. Needs the write right on both. The handler gets a child
    /// copy of the capability, once: whoever revokes it unbinds the
    /// handler.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `NotMapped` for a handler that is bound to nothing any more;
    /// `AlreadyBound` for one that has a notification;
    /// `RevokeInProgress` and `TooDeep` as for a copy. A refused call
    /// changes nothing.
    pub fn set_notification<H: Hardware>(
        &mut self,
        hw: &mut H,
        handler: SlotName,
        notification: SlotName,
    ) -> Result<(), Stop> {
        let hcap = self.written(handler, ObjectType::IrqHandler)?;
        self.written(notification, ObjectType::Notification)?;
        let h = hcap.object;
        let irq = h.irq(&self.mem)?.ok_or(Error::NotMapped)?;
        let own = SlotAt::in_handler(&self.mem, h, handler::NOTIFICATION)?;
        if !own.is_empty(&self.mem)? {
            return Err(Error::AlreadyBound.into());
        }
        self.derive_into(notification, own, h, Rights::WRITE, None, None)?;
        if !h.irq_state(&self.mem)?.stormed {
            hw.irq_set(&irq, true);
        }
        Ok(())
    }

    /// `IRQHandler.Ack`: the driver has seen to its device; the next
    /// arrival signals again. Returns whether the entries had been
    /// switched off for want of this and are on again; for a line,
    /// which every arrival switches off, it says no. Needs the write
    /// right.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `NotMapped` for a handler that is bound to nothing any more.
    pub fn ack<H: Hardware>(&mut self, hw: &mut H, handler: SlotName) -> Result<bool, Stop> {
        let (hcap, irq) = self.bound_handler(handler)?;
        let h = hcap.object;
        let was = h.irq_state(&self.mem)?.stormed;
        h.set_irq_state(&mut self.mem, IrqState::default())?;
        if was && self.delivers(h)? {
            hw.irq_set(&irq, true);
        }
        Ok(was && !irq.of_line())
    }

    /// One of a handler's own slots is being emptied: without the
    /// device's capability, or the notification's, it is bound to
    /// nothing, for good. The machine is told when the call's record
    /// is posted, and the handler stays until that is retired.
    pub(crate) fn handler_lost(&mut self, h: Header) -> Result<(), Fault> {
        let Some(irq) = h.irq(&self.mem)? else {
            return Ok(());
        };
        h.set_irq(&mut self.mem, None)?;
        h.set_irq_state(&mut self.mem, IrqState::default())?;
        if irq.of_refusals() {
            self.set_hears(irq.group, None)?;
        }
        self.note_handler(h, &irq)
    }

    /// The last capability to a handler is gone: so are its copies of
    /// the device's and the notification's. `rounds` as for
    /// [`Kernel::detach_thread`]: neither slot ever holds a handler
    /// or a thread.
    pub(crate) fn detach_handler(&mut self, h: Header, rounds: u8) -> Result<(), Fault> {
        for index in [handler::DEVICE, handler::NOTIFICATION] {
            let own = SlotAt::in_handler(&self.mem, h, index)?;
            if !own.is_empty(&self.mem)? {
                let fewer = rounds.checked_sub(1).ok_or(Fault::Corrupt(h.at()))?;
                self.clear_leaf(own, fewer)?;
            }
        }
        self.handler_lost(h)
    }

    /// A core that takes a device's interrupt runs and is not in a
    /// call, and if it had set its idle word that is over. Its block.
    fn begin_arrival(&mut self, core: u32) -> Result<Phys, Fault> {
        let own = self.block(core)?;
        self.started(own)?;
        if self.has_record(own)? {
            return Err(Fault::Corrupt(own));
        }
        if self.queues() && self.block_word(own, cb::IDLE)? != 0 {
            self.set_block_word(own, cb::IDLE, 0)?;
        }
        Ok(own)
    }

    /// An interrupt arrived on `core` at one of its vectors for
    /// handlers, and the core has taken the kernel's lock for it. The
    /// hardware layer acknowledges it to the interrupt controller
    /// whatever this returns. As an interrupt for a record does, it
    /// ends the halt of a core that had set its idle word, and the
    /// core looks at its queue of ready threads.
    ///
    /// # Errors
    /// A fault if there is no such core or vector, if the core waits
    /// (it takes no interrupt then), or if the kernel's memory is not
    /// what it must be.
    pub fn arrive<H: Hardware>(
        &mut self,
        core: u32,
        vector: u8,
        hw: &mut H,
    ) -> Result<Arrived, Fault> {
        let own = self.begin_arrival(core)?;
        let arrived = match self.vector_names(core, vector)? {
            None => Arrived::Nobodys,
            Some((at, born)) => {
                // The handler is there: a record that unbound it holds
                // it until this core has answered, and this core
                // names it no longer when it has.
                let h =
                    Header::lookup(&self.mem, self.keys, at, born)?.ok_or(Fault::Corrupt(own))?;
                let bound = h
                    .irq(&self.mem)?
                    .filter(|i| u32::from(i.core) == core && i.vector == vector);
                match bound {
                    Some(irq) if self.delivers(h)? => self.arrived(h, &irq, hw)?,
                    _ => Arrived::Unbound,
                }
            }
        };
        self.settle(Some(core), hw)?;
        Ok(arrived)
    }

    /// The IOMMU's own interrupt arrived on `core`, which has taken the
    /// kernel's lock for it, and the hardware layer has read in the log
    /// that accesses of these groups were refused. Each group's handler
    /// for that is signalled as by an arrival; `said` is told what
    /// became of each. Whose the refusal is is asked here and now: a
    /// handler that has gone since it was logged hears nothing.
    ///
    /// # Errors
    /// As [`Kernel::arrive`].
    pub fn refused<H: Hardware>(
        &mut self,
        core: u32,
        groups: &GroupSet,
        hw: &mut H,
        mut said: impl FnMut(u16, Arrived),
    ) -> Result<(), Fault> {
        let own = self.begin_arrival(core)?;
        let count = self.groups.map_or(0, |g| g.count);
        for n in 0..count {
            let word = groups.get(usize::from(n / 64)).copied().unwrap_or(0);
            if word.checked_shr(u32::from(n % 64)).unwrap_or(0) & 1 == 0 {
                continue;
            }
            let arrived = match self.hears(n)? {
                None => Arrived::Nobodys,
                Some((at, born)) => {
                    let h = Header::lookup(&self.mem, self.keys, at, born)?
                        .ok_or(Fault::Corrupt(own))?;
                    let irq = h.irq(&self.mem)?.ok_or(Fault::Corrupt(h.at()))?;
                    match self.delivers(h)? {
                        true => self.arrived(h, &irq, hw)?,
                        false => Arrived::Unbound,
                    }
                }
            };
            said(n, arrived);
        }
        self.settle(Some(core), hw)
    }

    /// The kernel spent `counts` on an interrupt on `core`, all of
    /// them with the lock held: the hardware layer says so as it
    /// leaves, for it has the clock. They are added to the core's
    /// count, and for a device's interrupt at `vector` to that of the
    /// handler the vector is bound to, if one still is. The wait for
    /// the lock is in neither: it is what other cores did, and a
    /// driver that could read it would learn of them.
    ///
    /// # Errors
    /// A fault if there is no such core or vector, or a link does
    /// not verify.
    pub fn interrupt_cost(
        &mut self,
        core: u32,
        vector: Option<u8>,
        counts: u64,
    ) -> Result<(), Fault> {
        let own = self.block(core)?;
        let all = self.block_word(own, cb::INTERRUPTS)?.wrapping_add(counts);
        self.set_block_word(own, cb::INTERRUPTS, all)?;
        let Some(vector) = vector else {
            return Ok(());
        };
        let Some((at, born)) = self.vector_names(core, vector)? else {
            return Ok(());
        };
        match Header::lookup(&self.mem, self.keys, at, born)? {
            Some(h) if h.kind(&self.mem)? == ObjectType::IrqHandler => {
                h.add_irq_spent(&mut self.mem, counts)
            }
            _ => Ok(()),
        }
    }

    /// `IRQHandler.Ack`'s answer: the counts the kernel has spent on
    /// the handler's interrupts. Needs the write right, as `Ack`.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn handler_cost(&self, handler: SlotName) -> Result<u64, Stop> {
        let h = self.written(handler, ObjectType::IrqHandler)?.object;
        Ok(h.irq_spent(&self.mem)?)
    }

    /// `SchedControl.InterruptTime`: the counts the kernel has spent
    /// on interrupts on a core. Needs the read right on the control
    /// object and no more: it only reads, and whoever watches a
    /// core's time need not be able to hand it out (review finding
    /// C-B-6).
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `BadArgument` for a core there is none of.
    pub fn interrupt_time(&self, control: SlotName, core: u32) -> Result<u64, Stop> {
        self.held(control, ObjectType::SchedControl, Rights::READ)?;
        if self.cores.is_none_or(|c| core >= u32::from(c.cores)) {
            return Err(Error::BadArgument.into());
        }
        Ok(self.interrupts_spent(core)?)
    }

    /// The counts the kernel has spent on interrupts on a core.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn interrupts_spent(&self, core: u32) -> Result<u64, Fault> {
        self.block_word(self.block(core)?, cb::INTERRUPTS)
    }

    /// The counts the kernel has spent on the interrupts of the
    /// handler a core's vector is bound to; `None` for a vector that
    /// is bound to none.
    ///
    /// # Errors
    /// A fault if there is no such core or vector, or a link does
    /// not verify.
    pub fn handler_spent(&self, core: u32, vector: u8) -> Result<Option<u64>, Fault> {
        let Some((at, born)) = self.vector_names(core, vector)? else {
            return Ok(None);
        };
        match Header::lookup(&self.mem, self.keys, at, born)? {
            Some(h) if h.kind(&self.mem)? == ObjectType::IrqHandler => {
                h.irq_spent(&self.mem).map(Some)
            }
            _ => Ok(None),
        }
    }

    fn arrived<H: Hardware>(&mut self, h: Header, irq: &Irq, hw: &mut H) -> Result<Arrived, Fault> {
        let mut state = h.irq_state(&self.mem)?;
        // Switched off, it counts no further: the IOMMU was told, and
        // what still arrives is what it had on its way.
        if state.stormed {
            return Ok(Arrived::Counted(h));
        }
        if state.pending {
            state.arrivals = state.arrivals.saturating_add(1);
            state.stormed = state.arrivals >= MOST_UNANSWERED;
            h.set_irq_state(&mut self.mem, state)?;
            if state.stormed {
                hw.irq_set(irq, false);
                hw.irq_forget(irq);
                return Ok(Arrived::Stormed(h));
            }
            return Ok(Arrived::Counted(h));
        }
        let own = SlotAt::in_handler(&self.mem, h, handler::NOTIFICATION)?;
        let cap = self.cap(own)?.ok_or(Fault::Corrupt(own.at()))?;
        if cap.kind != ObjectType::Notification || !has(cap.rights, Rights::WRITE) {
            return Err(Fault::Corrupt(own.at()));
        }
        let badge = own.badge(&self.mem)?;
        let bits = if badge == 0 { 1 } else { badge };
        let signalled = match self.signal_object(cap.object, bits) {
            Ok(signalled) => signalled,
            Err(Stop::Refused(_)) => return Err(Fault::Corrupt(own.at())),
            Err(Stop::Fault(fault)) => return Err(fault),
        };
        state.pending = true;
        // A line is still up: off until `Ack`.
        state.stormed = irq.of_line();
        h.set_irq_state(&mut self.mem, state)?;
        if state.stormed {
            hw.irq_set(irq, false);
        }
        Ok(Arrived::Delivered(h, signalled))
    }
}
