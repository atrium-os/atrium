//! Interrupts for drivers (hardware layer design §5e, H5-16).
//!
//! A device interrupts by naming an index; the machine looks the
//! index up in a table that belongs to the device's *group*, and the
//! table's entry says which core and which of that core's vectors.
//! An `IRQHandler` is one such entry, or a span of them, bound to a
//! notification.
//!
//! - **A handler is made only by `IrqControl.IssueHandler`**, from the
//!   caller's memory, for a group whose `Device` capability the caller
//!   gives with the write right. `Retype` makes none (review finding
//!   C14-1).
//! - **A handler holds a child copy of that Device capability in a
//!   slot of its own**, as a thread holds its address space. Whoever
//!   revokes the capability the handler was issued through takes the
//!   copy, and the handler is bound to nothing from that step on, for
//!   good: a driver that loses a device loses its interrupts (review
//!   finding C-H5-32). It holds the notification's capability the
//!   same way, takes one once, and is unbound for good when that
//!   goes too.
//! - **The kernel chooses the vector.** A core's vectors go round, so
//!   one given back is the last to be given again.
//! - **An arrival sets the notification once.** Until the driver
//!   acknowledges, further arrivals are only counted, and after
//!   [`MOST_UNANSWERED`] of them the entry is off until it does
//!   (review finding C-H5-31).
//! - **Nothing here waits.** How long the machine still acts on an
//!   entry that was taken out belongs to the joined model.

use crate::notify::Signalled;
use crate::state::{
    Cap, Error, Kind, Obj, ObjId, Rights, SlotRef, State, EXEC_GRANT_BITS, MAX_DEPTH,
};

/// How many entries a group's table has.
pub const ENTRIES: u8 = 64;
/// One index more, which is no entry of the table: "the unit refused
/// an access of this group" (kernel spec §7.5). A handler for it is one
/// like any other, but that nothing arrives for it at a core: the
/// kernel reads the unit's log and makes the signal itself. So it has
/// no vector, and its core is given as nought.
pub const REFUSED: u8 = ENTRIES;
/// The first index that means a line of the group's: a wire to the
/// interrupt controller, which stays up until the driver has seen to
/// the device, or an edge on one. It has one arrival for each `Ack`.
pub const FIRST_LINE: u8 = 96;
/// The most lines a group has.
pub const MOST_LINES: u8 = 32;
/// How many groups have lines in this model.
pub(crate) const LINED: usize = 4;
/// The vector of a handler that has none.
pub const NO_VECTOR: u8 = u8::MAX;
/// The most entries one handler spans.
pub const MOST_SPAN: u8 = 32;
/// How many arrivals a handler counts while one is unacknowledged
/// before its entry is switched off.
pub const MOST_UNANSWERED: u8 = 3;
/// How many vectors a core has for handlers, unless the state was
/// given another number ([`State::with_vectors`]).
pub(crate) const VECTORS: u8 = 2;
/// The most cores a handler can name here.
pub(crate) const MOST_CORES: usize = 8;
pub(crate) const MOST_CORES_U8: u8 = 8;
const _: () = assert!(MOST_CORES == 8);

/// What a bound handler is bound to.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Irq {
    /// The group of devices.
    pub group: u16,
    /// The first index of the group's table.
    pub index: u8,
    /// How many indexes from there: a power of two.
    pub count: u8,
    /// The core the interrupt arrives on.
    pub core: u8,
    /// Which of that core's vectors, counted from the first that is
    /// open to handlers.
    pub vector: u8,
}

impl Irq {
    /// Whether it is for the group's refused accesses.
    #[must_use]
    pub fn of_refusals(&self) -> bool {
        self.index == REFUSED
    }

    /// Whether it is for one of the group's lines.
    #[must_use]
    pub fn of_line(&self) -> bool {
        self.index >= FIRST_LINE
    }

    /// The index after the last.
    fn end(&self) -> u16 {
        u16::from(self.index).saturating_add(u16::from(self.count))
    }

    pub(crate) fn spans(&self, group: u16, index: u8) -> bool {
        self.group == group && index >= self.index && u16::from(index) < self.end()
    }

    pub(crate) fn meets(&self, other: &Irq) -> bool {
        self.group == other.group
            && u16::from(self.index) < other.end()
            && u16::from(other.index) < self.end()
    }
}

/// What became of an interrupt a device raised.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Fired {
    /// No enabled entry: the machine refused it.
    Refused,
    /// It reached a handler whose last arrival is unacknowledged, and
    /// was counted.
    Counted(ObjId),
    /// The same, and with it the count reached the limit: the entry
    /// is off.
    Stormed(ObjId),
    /// The handler's notification was signalled.
    Delivered(ObjId, Signalled),
}

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// The slot of the root CNode where [`State::with_irq_control`]
    /// puts the IrqControl capability, for as long as nothing has
    /// moved it.
    pub fn irq_control_slot(&self) -> Option<SlotRef> {
        (0..CN)
            .filter_map(|i| u16::try_from(i).ok())
            .map(|index| SlotRef {
                cnode: Self::ROOT_CNODE,
                index,
            })
            .find(|slot| {
                self.cap(*slot)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.kind == Kind::IrqControl)
            })
    }

    /// Give a freshly booted state the IrqControl: the one object
    /// through which interrupt handlers are made. Its capability
    /// goes into the free slot of the root CNode furthest from the
    /// start among those before the SchedControl's (where the kernel
    /// puts it), the object into the free place furthest from the
    /// start.
    ///
    /// # Errors
    /// `BadArgument` if the tables have no room.
    pub fn with_irq_control(self) -> Result<Self, Error> {
        let mut s = self;
        let id = (0..OBJS)
            .rev()
            .filter_map(|i| u16::try_from(i).ok().map(ObjId))
            .find(|id| s.obj(*id).is_ok_and(|o| o.kind.is_none()))
            .ok_or(Error::BadArgument)?;
        let slot = (0..usize::from(Self::sched_control_slot().index))
            .rev()
            .filter_map(|i| u16::try_from(i).ok())
            .map(|index| SlotRef {
                cnode: Self::ROOT_CNODE,
                index,
            })
            .find(|slot| s.slot(*slot).is_ok_and(|x| x.cap.is_none()))
            .ok_or(Error::BadArgument)?;
        *s.obj_mut(id)? = Obj {
            kind: Some(Kind::IrqControl),
            base: (1u64 << 54) | (1u64 << 20),
            bits: EXEC_GRANT_BITS,
            caps: 1,
            zeroed: true,
            ..Obj::FREE
        };
        s.slot_mut(slot)?.cap = Some(Cap {
            obj: id,
            kind: Kind::IrqControl,
            rights: Rights::ALL,
            badge: 0,
            bound: None,
            ticket: None,
        });
        Ok(s)
    }

    /// A state whose cores each have `vectors` vectors for handlers.
    #[must_use]
    pub fn with_vectors(mut self, vectors: u8) -> Self {
        self.vectors = vectors;
        self
    }

    /// A state with `cores` cores for interrupts to arrive on: up to
    /// the most this model can name.
    #[must_use]
    pub fn with_handler_cores(mut self, cores: u8) -> Self {
        self.handler_cores = cores.min(MOST_CORES_U8);
        self
    }

    /// The slot inside a handler that holds its copy of the device's
    /// capability.
    pub(crate) fn handler_device_slot(handler: ObjId) -> SlotRef {
        SlotRef {
            cnode: handler,
            index: 0,
        }
    }

    /// The slot inside a handler that holds its copy of the
    /// notification's capability.
    pub(crate) fn handler_notification_slot(handler: ObjId) -> SlotRef {
        SlotRef {
            cnode: handler,
            index: 1,
        }
    }

    fn handlers(&self) -> impl Iterator<Item = (ObjId, &Obj)> + '_ {
        (0..OBJS)
            .filter_map(|i| u16::try_from(i).ok().map(ObjId))
            .filter_map(|id| self.obj(id).ok().map(|o| (id, o)))
            .filter(|(_, o)| o.kind == Some(Kind::IrqHandler))
    }

    /// `from` and `more`, round a core's `vectors`.
    fn round(from: u8, more: u8, vectors: u8) -> u8 {
        u16::from(from)
            .saturating_add(u16::from(more))
            .checked_rem(u16::from(vectors))
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(0)
    }

    /// The vector the next handler on `core` gets: the first free one
    /// from where the core's turn stands.
    fn free_vector(&self, core: u8) -> Result<u8, Error> {
        let turn = *self
            .vector_turn
            .get(usize::from(core))
            .filter(|_| core < self.handler_cores)
            .ok_or(Error::BadArgument)?;
        (0..self.vectors)
            .map(|n| Self::round(turn, n, self.vectors))
            .find(|v| {
                !self
                    .handlers()
                    .any(|(_, o)| o.irq.is_some_and(|i| i.core == core && i.vector == *v))
            })
            .ok_or(Error::NoVector)
    }

    /// `IrqControl.IssueHandler`: a handler for `count` entries from
    /// `index` of the table of the group whose `Device` capability is
    /// in `device`, made from `untyped` into the empty slot `dst`,
    /// with its interrupts arriving on `core`. Needs the write right
    /// on the control and on the device capability, and what `Retype`
    /// needs on the memory.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `BadArgument` for a span that is no power of two up to
    /// [`MOST_SPAN`], an index that is no multiple of it, a span
    /// beyond the table, or a core this state cannot name; for
    /// [`REFUSED`], any count but one and any core but nought;
    /// `AlreadyBound` if a handler has one of the entries; `NoVector`
    /// if the core has none left; what `Retype` and a copy refuse
    /// with. A refused call changes nothing.
    pub fn issue_handler(
        &mut self,
        control: SlotRef,
        untyped: SlotRef,
        device: SlotRef,
        span: (u8, u8),
        core: u8,
        dst: SlotRef,
    ) -> Result<(), Error> {
        let irq = self.may_issue_handler(control, device, span, core)?;
        // Tried on a copy, so that a refusal leaves nothing made.
        let mut next = self.clone();
        next.retype_inner(untyped, Kind::IrqHandler, 0, &[dst])?;
        let handler = next.cap(dst)?.ok_or(Error::Internal)?.obj;
        let mask = Rights::NONE;
        next.derive_into(
            device,
            Self::handler_device_slot(handler),
            mask,
            None,
            None,
            None,
        )?;
        next.obj_mut(handler)?.irq = Some(irq);
        let turn = next.vector_turn.get_mut(usize::from(core));
        if let Some(turn) = turn.filter(|_| !irq.of_refusals()) {
            *turn = Self::round(irq.vector, 1, next.vectors);
        }
        *self = next;
        Ok(())
    }

    /// A state in which `group` has `count` lines.
    ///
    /// # Errors
    /// `BadArgument` for a group this model gives none, or too many.
    pub fn with_lines(mut self, group: u16, count: u8) -> Result<Self, Error> {
        let lines = self.lines.get_mut(usize::from(group));
        *lines
            .filter(|_| count <= MOST_LINES)
            .ok_or(Error::BadArgument)? = count;
        Ok(self)
    }

    /// Whether `index` is one of the group's lines.
    #[must_use]
    pub fn is_line(&self, group: u16, index: u8) -> bool {
        let has = self.lines.get(usize::from(group)).copied().unwrap_or(0);
        index.checked_sub(FIRST_LINE).is_some_and(|line| line < has)
    }

    /// What [`State::issue_handler`] checks before it looks at the
    /// memory the handler is made from or the slot it goes to, and
    /// what the handler would be bound to. With all of this in order
    /// the kernel says `Busy` where the machine has yet to forget an
    /// earlier handler.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`,
    /// `BadArgument`, `AlreadyBound`, `NoVector`; `RevokeInProgress`
    /// and `TooDeep` if the device's capability cannot be copied.
    pub fn may_issue_handler(
        &self,
        control: SlotRef,
        device: SlotRef,
        (index, count): (u8, u8),
        core: u8,
    ) -> Result<Irq, Error> {
        self.written(control, Kind::IrqControl)?;
        let vcap = self.written(device, Kind::Device)?;
        let group = self.group_of(vcap.obj).ok_or(Error::Internal)?;
        let refusals = index == REFUSED;
        let in_table = count.is_power_of_two()
            && count <= MOST_SPAN
            && index.checked_rem(count) == Some(0)
            && u16::from(index).saturating_add(u16::from(count)) <= u16::from(ENTRIES);
        let line = count == 1 && self.is_line(group, index);
        if !(in_table || line || refusals && count == 1 && core == 0) {
            return Err(Error::BadArgument);
        }
        let mut irq = Irq {
            group,
            index,
            count,
            core,
            vector: 0,
        };
        if self
            .handlers()
            .any(|(_, o)| o.irq.is_some_and(|i| i.meets(&irq)))
        {
            return Err(Error::AlreadyBound);
        }
        irq.vector = if refusals {
            NO_VECTOR
        } else {
            self.free_vector(core)?
        };
        // The handler gets a copy of the device's capability.
        if self.blocked(vcap.obj)? {
            return Err(Error::RevokeInProgress);
        }
        if self.slot(device)?.depth >= MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        Ok(irq)
    }

    /// `IRQHandler.SetNotification`: arrivals signal this notification
    /// from now on, with the bits of the capability's badge. Needs
    /// WRITE on both. The handler gets a child copy of the
    /// capability, once: whoever revokes it unbinds the handler.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`; `NotMapped`
    /// for a handler that is bound to nothing any more;
    /// `AlreadyBound` for one that has a notification;
    /// `RevokeInProgress` and `TooDeep` as for a copy. A refused call
    /// changes nothing.
    pub fn set_notification(
        &mut self,
        handler: SlotRef,
        notification: SlotRef,
    ) -> Result<(), Error> {
        let hcap = self.written(handler, Kind::IrqHandler)?;
        self.written(notification, Kind::Notification)?;
        if self.obj(hcap.obj)?.irq.is_none() {
            return Err(Error::NotMapped);
        }
        let own = Self::handler_notification_slot(hcap.obj);
        if self.slot(own)?.cap.is_some() {
            return Err(Error::AlreadyBound);
        }
        let mut next = self.clone();
        next.derive_into(notification, own, Rights::WRITE, None, None, None)?;
        *self = next;
        Ok(())
    }

    fn acknowledge(&mut self, handler: ObjId) -> Result<bool, Error> {
        let h = self.obj_mut(handler)?;
        // Every arrival switches a line off, so that says nothing.
        let was = h.stormed && !h.irq.is_some_and(|i| i.of_line());
        h.pending = false;
        h.arrivals = 0;
        h.stormed = false;
        Ok(was)
    }

    /// `IRQHandler.Ack`: the driver has seen to its device; the next
    /// arrival signals again. Returns whether the entry had been
    /// switched off for want of this and is on again. Needs WRITE.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`; `NotMapped`
    /// for a handler that is bound to nothing any more.
    pub fn ack(&mut self, handler: SlotRef) -> Result<bool, Error> {
        let hcap = self.written(handler, Kind::IrqHandler)?;
        if self.obj(hcap.obj)?.irq.is_none() {
            return Err(Error::NotMapped);
        }
        self.acknowledge(hcap.obj)
    }

    /// One of a handler's own slots is being emptied: without the
    /// device's capability, or the notification's, it is bound to
    /// nothing, for good.
    pub(crate) fn handler_lost(&mut self, slot: SlotRef) -> Result<(), Error> {
        self.obj_mut(slot.cnode)?.irq = None;
        self.acknowledge(slot.cnode).map(|_| ())
    }

    /// The last capability to a handler is gone: so are its copies of
    /// the device's and the notification's.
    pub(crate) fn detach_handler(&mut self, handler: ObjId) -> Result<(), Error> {
        for slot in [
            Self::handler_device_slot(handler),
            Self::handler_notification_slot(handler),
        ] {
            if self.slot(slot)?.cap.is_some() {
                self.clear_leaf(slot)?;
            }
        }
        let h = self.obj_mut(handler)?;
        h.irq = None;
        Ok(())
    }

    /// Whether the handler has a notification to signal.
    pub(crate) fn handler_delivers(&self, handler: ObjId) -> bool {
        self.slot(Self::handler_notification_slot(handler))
            .is_ok_and(|s| s.cap.is_some())
    }

    /// The handler whose entry a device of `group` reaches with
    /// `index`, if the entry is one the machine delivers by: bound,
    /// with a notification, and not switched off.
    pub fn handler_for(&self, group: u16, index: u8) -> Option<ObjId> {
        self.handlers()
            .find(|(_, o)| o.irq.is_some_and(|i| i.spans(group, index)))
            .filter(|(id, o)| !o.stormed && self.handler_delivers(*id))
            .map(|(id, _)| id)
    }

    /// The machine's doing, not a call: a device of `group` raises the
    /// interrupt it names by `index`.
    ///
    /// # Errors
    /// `Internal` if the state is inconsistent.
    pub fn fire(&mut self, group: u16, index: u8) -> Result<Fired, Error> {
        match self.handler_for(group, index) {
            Some(handler) => self.arrive(handler),
            None => Ok(Fired::Refused),
        }
    }

    /// The kernel read in the unit's log that an access of a device of
    /// `group` was refused. Nobody hears of it unless a handler is
    /// bound for that, with a notification, and not switched off.
    ///
    /// # Errors
    /// `Internal` if the state is inconsistent.
    pub fn refused(&mut self, group: u16) -> Result<Fired, Error> {
        self.fire(group, REFUSED)
    }

    /// Whether the unit is to say what it refuses the group: exactly
    /// while somebody hears it.
    #[must_use]
    pub fn listens(&self, group: u16) -> bool {
        self.handler_for(group, REFUSED).is_some()
    }

    /// An interrupt arrives for `handler`, which the machine's entry
    /// named: what the core it arrives on does.
    ///
    /// # Errors
    /// `Internal` if the handler is none, or has no notification.
    pub(crate) fn arrive(&mut self, handler: ObjId) -> Result<Fired, Error> {
        let h = *self.obj(handler)?;
        if h.kind != Some(Kind::IrqHandler) {
            return Err(Error::Internal);
        }
        // Switched off, it counts no further: the units were told, and
        // what still arrives is what they had on its way.
        if h.stormed {
            return Ok(Fired::Counted(handler));
        }
        if h.pending {
            let h = self.obj_mut(handler)?;
            h.arrivals = h.arrivals.saturating_add(1);
            if h.arrivals >= MOST_UNANSWERED {
                h.stormed = true;
                return Ok(Fired::Stormed(handler));
            }
            return Ok(Fired::Counted(handler));
        }
        let cap = self
            .slot(Self::handler_notification_slot(handler))?
            .cap
            .ok_or(Error::Internal)?;
        let bits = if cap.badge == 0 { 1 } else { cap.badge };
        let signalled = self.signal_object(cap.obj, bits)?;
        let h = self.obj_mut(handler)?;
        h.pending = true;
        h.stormed = h.irq.is_some_and(|i| i.of_line());
        Ok(Fired::Delivered(handler, signalled))
    }

    /// What the handler is bound to.
    pub fn irq_of(&self, handler: ObjId) -> Option<Irq> {
        self.obj(handler)
            .ok()
            .filter(|o| o.kind == Some(Kind::IrqHandler))
            .and_then(|o| o.irq)
    }

    /// Whether an arrival is unacknowledged, how many more were
    /// counted, and whether the entry is switched off.
    pub fn irq_state(&self, handler: ObjId) -> Option<(bool, u8, bool)> {
        self.obj(handler)
            .ok()
            .filter(|o| o.kind == Some(Kind::IrqHandler))
            .map(|o| (o.pending, o.arrivals, o.stormed))
    }
}
