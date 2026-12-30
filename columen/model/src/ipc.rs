//! Capabilities passed in a message (kernel spec §3.3, §4.2, §6.1; review
//! findings C3-4, C6-3 and C31-4).
//!
//! Only the transfer: one message through an endpoint, from a sender that
//! is at the endpoint to a receiver that waits there. Queues, blocking
//! and Reply objects are not here.
//!
//! - **Sending capabilities needs the grant right** on the sender's
//!   capability to the endpoint, besides the write right every send
//!   needs. Receiving needs the read right. The receiver says how many
//!   capabilities it will take by naming empty slots; it names none and
//!   gets none.
//! - **All or nothing.** If any capability cannot be delivered (too many
//!   for the slots offered, a slot that is not empty, a revoke in the
//!   way, a copy too deep) the send is refused and nothing has changed,
//!   on either side. Nothing is dropped silently.
//! - **A capability given away is moved**: it keeps its place in the
//!   derivation tree and its rights, the owner's right included, and
//!   costs no depth. It arrives with no mapping: a frame capability is
//!   unmapped first, and what ran through a ticket or a bound grant is
//!   unmapped too, or the receiver would hold a mapping in the sender's
//!   address space. A page table that is installed is not given away:
//!   its holder takes it out first, or the receiver could take the
//!   sender's translations apart (review finding C42-3).
//! - **The receiver says what it accepts** ([`Accept`]): whether it takes
//!   capabilities given away at all, whether it takes one with the
//!   owner's right, and which kinds. Whoever deletes a capability pays
//!   for what goes with it, so a server that took whatever a client
//!   chose to give it could be handed the client's teardown to pay for
//!   (review finding C42-1). A send with anything the receiver does not
//!   accept is refused whole.
//! - **A slot is named once in a send**, by either side. With a CNode
//!   both sides reach, a slot the sender empties is not one the receiver
//!   fills, and every slot received into was empty when the send began
//!   (review finding C42-2).
//! - **A capability the sender keeps is copied**: the receiver gets a
//!   child of it, one level down, never with the owner's right.
//! - **The unbound ExecGrant passes only from its owner**, moved or
//!   copied. Whoever was handed it to use cannot hand it on (review
//!   finding C5-1, which a move through an endpoint would get round).

use crate::state::{Error, Kind, Rights, SlotRef, State};
use crate::{ObjId, Reach, SlotAddr};

/// How many capabilities one message carries at most.
pub const MAX_MESSAGE_CAPS: usize = 3;

/// What the sender does with a capability it puts in a message.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Give {
    /// Give it away: it leaves the sender's slot.
    Move,
    /// Keep it and give a copy with at most these rights, never the
    /// owner's right.
    Copy(Rights),
}

/// A set of object kinds.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Kinds(u32);

impl Kinds {
    /// No kind.
    pub const NONE: Kinds = Kinds(0);
    /// Every kind.
    pub const ALL: Kinds = Kinds(u32::MAX);

    const fn bit(kind: Kind) -> u32 {
        match kind {
            Kind::Untyped => 1,
            Kind::CNode => 1 << 1,
            Kind::Endpoint => 1 << 2,
            Kind::Notification => 1 << 3,
            Kind::Frame => 1 << 4,
            Kind::AddressSpace => 1 << 5,
            Kind::DmaDomain => 1 << 6,
            Kind::PageTable => 1 << 7,
            Kind::ExecGrant => 1 << 8,
            Kind::IommuControl => 1 << 9,
            Kind::Thread => 1 << 10,
            Kind::SchedContext => 1 << 11,
            Kind::SchedControl => 1 << 12,
            Kind::Reply => 1 << 13,
            Kind::Device => 1 << 14,
            Kind::IrqControl => 1 << 15,
            Kind::IrqHandler => 1 << 16,
            Kind::IoPorts => 1 << 17,
        }
    }

    /// This set and `kind`.
    #[must_use]
    pub const fn with(self, kind: Kind) -> Kinds {
        Kinds(self.0 | Kinds::bit(kind))
    }

    /// This set without `kind`.
    #[must_use]
    pub const fn without(self, kind: Kind) -> Kinds {
        Kinds(self.0 & !Kinds::bit(kind))
    }

    /// Whether `kind` is in the set.
    #[must_use]
    pub const fn contains(self, kind: Kind) -> bool {
        self.0 & Kinds::bit(kind) != 0
    }
}

/// What a receiver accepts of the capabilities in a message. It is part
/// of the receive, like the slots: the sender has no say in it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Accept {
    /// Capabilities given away. Without this only copies arrive, and a
    /// copy is never the sender's last hold on anything.
    pub moved: bool,
    /// Capabilities with the owner's right, whose deletion takes back
    /// everything made through them, at the deleter's cost.
    pub owner: bool,
    /// The kinds of object.
    pub kinds: Kinds,
}

impl Accept {
    /// Whatever is sent.
    pub const ANY: Accept = Accept {
        moved: true,
        owner: true,
        kinds: Kinds::ALL,
    };
    /// Copies only, and no CNode: what a server takes from clients it
    /// does not trust. A copy can become the last capability to its
    /// object, when the sender deletes its own, and deleting the last
    /// capability to a CNode costs a step for every slot in it and in
    /// the CNodes only it holds. No other kind's last capability costs
    /// its deleter more than a bounded number of steps (review of change
    /// set 43), except an endpoint's, which costs a step for every
    /// thread waiting there: no endpoint either.
    pub const COPIES: Accept = Accept {
        moved: false,
        owner: false,
        kinds: Kinds::ALL.without(Kind::CNode).without(Kind::Endpoint),
    };

    pub(crate) fn takes(self, rights: Rights, kind: Kind, give: Give) -> bool {
        let moved = give == Give::Move;
        (self.moved || !moved)
            && (self.owner || !moved || !rights.contains(Rights::REVOKE))
            && self.kinds.contains(kind)
    }
}

pub(crate) type Items = [Option<(SlotRef, Give)>; MAX_MESSAGE_CAPS];
pub(crate) type Slots = [Option<SlotRef>; MAX_MESSAGE_CAPS];

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// Send one message through the endpoint named by the sender's
    /// capability in `via` to a receiver waiting with its capability in
    /// `at`. The capabilities in `items` go, in order, into the empty
    /// slots `into` that the receiver named, if they are all of what it
    /// accepts. Returns the badge of the sender's endpoint capability,
    /// which the receiver is told.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`; `WrongKind` if `via` or `at` is not an
    /// endpoint capability; `BadArgument` if they name different
    /// endpoints, if there are more than [`MAX_MESSAGE_CAPS`] items, or
    /// if a slot is named twice, by one side or by both; `NoRights`
    /// without WRITE on `via`, without GRANT on `via` when there are
    /// items, without READ on `at`, or for an unbound ExecGrant that is
    /// not its owner's; `NotAccepted` if the receiver does not accept an
    /// item; `OccupiedSlot` if the receiver named fewer slots than there
    /// are items or one that is not empty; `AlreadyMapped` for giving
    /// away a page table that is installed; `RevokeInProgress` and
    /// `TooDeep` as for `copy` and `move_cap`. A refused send changes
    /// nothing.
    pub fn send(
        &mut self,
        via: SlotRef,
        items: &[(SlotRef, Give)],
        at: SlotRef,
        into: &[SlotRef],
        accept: Accept,
    ) -> Result<u64, Error> {
        let mut given: Items = [None; MAX_MESSAGE_CAPS];
        let mut slots: Slots = [None; MAX_MESSAGE_CAPS];
        if items.len() > MAX_MESSAGE_CAPS {
            return Err(Error::BadArgument);
        }
        for (place, item) in given.iter_mut().zip(items) {
            *place = Some(*item);
        }
        // Slots the receiver named beyond what a message can carry are
        // of no interest.
        for (place, slot) in slots.iter_mut().zip(into) {
            *place = Some(*slot);
        }
        self.transfer(via, given, at, slots, accept)
    }

    /// [`State::send`] as two cells make it: the sender, `from` = its
    /// root CNode and where its endpoint capability is, names its slots
    /// by address, and so does the receiver, `to`. A capability moved out of a CNode
    /// reached through a capability needs what `Move` needs there; one
    /// copied needs what `Copy` needs; a slot to receive into needs what
    /// placing a capability needs (kernel spec §4.2).
    ///
    /// # Errors
    /// As `send` and [`State::resolve`].
    pub fn send_at(
        &mut self,
        from: (ObjId, SlotAddr),
        items: &[(SlotAddr, Give)],
        to: (ObjId, SlotAddr),
        into: &[SlotAddr],
        accept: Accept,
    ) -> Result<u64, Error> {
        let (sender, via) = from;
        let (receiver, at) = to;
        let via = self.resolve(sender, via, Reach::Use)?;
        let at = self.resolve(receiver, at, Reach::Use)?;
        if items.len() > MAX_MESSAGE_CAPS {
            return Err(Error::BadArgument);
        }
        let mut given: Items = [None; MAX_MESSAGE_CAPS];
        for (place, (addr, give)) in given.iter_mut().zip(items) {
            let slot = match give {
                Give::Move => self.resolve_removal(
                    sender,
                    *addr,
                    Reach::Take,
                    Reach::Take.needs().union(Reach::Own.needs()),
                )?,
                Give::Copy(_) => self.resolve(sender, *addr, Reach::Use)?,
            };
            *place = Some((slot, *give));
        }
        let mut slots: Slots = [None; MAX_MESSAGE_CAPS];
        for (place, addr) in slots.iter_mut().zip(into) {
            *place = Some(self.resolve(receiver, *addr, Reach::Place)?);
        }
        self.transfer(via, given, at, slots, accept)
    }

    fn transfer(
        &mut self,
        via: SlotRef,
        items: Items,
        at: SlotRef,
        into: Slots,
        accept: Accept,
    ) -> Result<u64, Error> {
        let scap = self.cap(via)?.ok_or(Error::EmptySlot)?;
        let rcap = self.cap(at)?.ok_or(Error::EmptySlot)?;
        if scap.kind != Kind::Endpoint || rcap.kind != Kind::Endpoint {
            return Err(Error::WrongKind);
        }
        if scap.obj != rcap.obj {
            return Err(Error::BadArgument);
        }
        let carries = items.iter().any(Option::is_some);
        if !scap.rights.contains(Rights::WRITE)
            || !rcap.rights.contains(Rights::READ)
            || (carries && !scap.rights.contains(Rights::GRANT))
        {
            return Err(Error::NoRights);
        }
        self.hand_over(items, into, accept)?;
        Ok(scap.badge)
    }

    /// The transfer itself, once the two sides are known to be allowed
    /// to meet: all of `items` into `into`, or nothing.
    pub(crate) fn hand_over(
        &mut self,
        items: Items,
        into: Slots,
        accept: Accept,
    ) -> Result<(), Error> {
        // No slot twice, on either side.
        let twice = |slots: &mut dyn Iterator<Item = SlotRef>| {
            let mut seen: Slots = [None; MAX_MESSAGE_CAPS];
            for (slot, place) in slots.zip(seen.iter_mut()) {
                *place = Some(slot);
            }
            seen.iter()
                .enumerate()
                .any(|(i, a)| a.is_some() && seen.iter().skip(i.saturating_add(1)).any(|b| b == a))
        };
        if twice(&mut items.iter().flatten().map(|(s, _)| *s))
            || twice(&mut into.iter().flatten().copied())
        {
            return Err(Error::BadArgument);
        }
        // Nor one slot by both sides: what the sender empties is not
        // received into, and nothing received is sent on by a later item.
        if items
            .iter()
            .flatten()
            .any(|(s, _)| into.iter().flatten().any(|d| d == s))
        {
            return Err(Error::BadArgument);
        }
        // Everything is judged as it was when the send began: what the
        // receiver accepts, and that the slots it named are empty.
        for (item, dst) in items.iter().zip(into.iter()) {
            let Some((src, give)) = *item else { continue };
            let cap = self.cap(src)?.ok_or(Error::EmptySlot)?;
            if !accept.takes(cap.rights, cap.kind, give) {
                return Err(Error::NotAccepted);
            }
            let dst = dst.ok_or(Error::OccupiedSlot)?;
            if self.slot(dst)?.cap.is_some() {
                return Err(Error::OccupiedSlot);
            }
        }
        // Tried on a copy: a refusal part way leaves nothing behind.
        let mut next = self.clone();
        for (item, dst) in items.iter().zip(into.iter()) {
            let Some((src, give)) = *item else { continue };
            let dst = dst.ok_or(Error::OccupiedSlot)?;
            match give {
                Give::Copy(mask) => next.copy(src, dst, mask)?,
                Give::Move => next.give_away(src, dst)?,
            }
        }
        *self = next;
        Ok(())
    }

    /// Move a capability to another cell's slot: unmapped, and with
    /// nothing mapped through it.
    fn give_away(&mut self, src: SlotRef, dst: SlotRef) -> Result<(), Error> {
        self.validate(src)?;
        let s = *self.slot(src)?;
        let cap = s.cap.filter(|_| !s.zombie).ok_or(Error::EmptySlot)?;
        if cap.kind == Kind::ExecGrant
            && cap.bound.is_none()
            && cap.ticket.is_none()
            && !cap.rights.contains(Rights::REVOKE)
        {
            return Err(Error::NoRights);
        }
        if cap.kind == Kind::PageTable && self.table_place(cap.obj).is_some_and(|(_, there)| there)
        {
            return Err(Error::AlreadyMapped);
        }
        if let Some(frame) = s.runs {
            self.drop_mapping(frame)?;
        }
        self.drop_mapping(src)?;
        self.move_cap(src, dst)
    }
}
