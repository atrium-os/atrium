//! The capability operations of kernel spec §4.2, as far as this model goes.

use crate::ports::narrower;
use crate::state::{
    Budget, Cap, Error, Halt, Kind, Obj, ObjId, Progress, Rights, Slot, SlotRef, State, MAX_DEPTH,
    MAX_RETYPE, MIN_UNTYPED_BITS,
};
use crate::state::{FRAME_BITS, HEADER_BITS, MAX_FRAME_BITS};

/// Turn an internal stop into the public result.
fn finish(r: Result<(), Halt>) -> Result<Progress, Error> {
    match r {
        Ok(()) => Ok(Progress::Done),
        Err(Halt::Preempted) => Ok(Progress::Preempted),
        Err(Halt::Fault(e)) => Err(e),
    }
}

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// Finish every destruction in progress, wherever it is. Not a kernel
    /// operation: it stands for the holders of the zombies, or of anything
    /// above them in the tree, coming back to finish their work.
    ///
    /// # Errors
    /// Only `Internal`.
    pub fn settle(&mut self, budget: u32) -> Result<Progress, Error> {
        let mut b = Budget::new(budget);
        finish(self.finish_all(&mut b))
    }

    /// Copy the capability in `src` to the empty slot `dst`, keeping only the
    /// rights also in `mask`. The copy becomes a child of `src`.
    ///
    /// Constant-time: it never does anyone else's pending work.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `OccupiedSlot`, and `RevokeInProgress` if
    /// a revoke is running on any capability to the object or to an untyped
    /// object it was made from.
    pub fn copy(&mut self, src: SlotRef, dst: SlotRef, mask: Rights) -> Result<(), Error> {
        self.derive(src, dst, mask.without(Rights::REVOKE), None, None, None)
    }

    /// Like [`State::copy`], but the copy may keep [`Rights::REVOKE`] if the
    /// source has it and `mask` asks for it. The holder of the copy becomes
    /// a co-owner: it can revoke, make objects from untyped memory, and
    /// while it revokes, stop the other holders deriving. A plain `copy`
    /// never passes that on, whatever the mask, so that handing a
    /// capability to someone is not by accident handing them that
    /// (review finding C3-1).
    ///
    /// # Errors
    /// As `copy`.
    pub fn copy_owner(&mut self, src: SlotRef, dst: SlotRef, mask: Rights) -> Result<(), Error> {
        self.derive(src, dst, mask, None, None, None)
    }

    /// Like [`State::copy`], and also set the badge. Only unbadged endpoint
    /// and notification capabilities can be badged, and only once.
    ///
    /// # Errors
    /// As `copy`, plus `NotBadgeable` and `BadArgument` (a zero badge).
    pub fn mint(
        &mut self,
        src: SlotRef,
        dst: SlotRef,
        mask: Rights,
        badge: u64,
    ) -> Result<(), Error> {
        self.derive(src, dst, mask, Some(badge), None, None)
    }

    pub(crate) fn derive(
        &mut self,
        src: SlotRef,
        dst: SlotRef,
        mask: Rights,
        badge: Option<u64>,
        bind: Option<(ObjId, u64)>,
        ticket: Option<(ObjId, u64)>,
    ) -> Result<(), Error> {
        self.validate(dst)?;
        self.derive_into(src, dst, mask, badge, bind, ticket)
    }

    /// [`State::derive`] into a slot the caller of this function vouches
    /// for: a CNode slot already validated, or a thread's own slot, which
    /// no slot reference a cell can name reaches.
    pub(crate) fn derive_into(
        &mut self,
        src: SlotRef,
        dst: SlotRef,
        mask: Rights,
        badge: Option<u64>,
        bind: Option<(ObjId, u64)>,
        ticket: Option<(ObjId, u64)>,
    ) -> Result<(), Error> {
        self.validate(src)?;
        let s = *self.slot(src)?;
        let cap = s.cap.filter(|_| !s.zombie).ok_or(Error::EmptySlot)?;
        if self.slot(dst)?.cap.is_some() {
            return Err(Error::OccupiedSlot);
        }
        // Nothing is derived from an object under revoke, and nothing is
        // put into a CNode that a revoke is about to destroy.
        if self.blocked(cap.obj)? || self.blocked(dst.cnode)? {
            return Err(Error::RevokeInProgress);
        }
        // The unbound ExecGrant is the authority to vouch for code. Only
        // its owner passes it on; whoever was handed it to use cannot
        // (review finding C5-1). Making a ticket is using it, not passing
        // it on.
        if cap.kind == Kind::ExecGrant
            && ticket.is_none()
            && cap.bound.is_none()
            && cap.ticket.is_none()
            && !cap.rights.contains(Rights::REVOKE)
        {
            return Err(Error::NoRights);
        }
        let depth = s
            .depth
            .checked_add(1)
            .filter(|d| *d <= MAX_DEPTH)
            .ok_or(Error::TooDeep)?;
        let minting = badge.is_some();
        let badge = match badge {
            None => cap.badge,
            Some(0) => return Err(Error::BadArgument),
            Some(b) if cap.kind == Kind::IoPorts => {
                if !narrower(cap.badge, b) {
                    return Err(Error::BadArgument);
                }
                b
            }
            Some(_) if !cap.kind.badgeable() || cap.badge != 0 => return Err(Error::NotBadgeable),
            Some(b) => b,
        };
        let born = self.stamp()?;
        let o = self.obj_mut(cap.obj)?;
        o.caps = o.caps.checked_add(1).ok_or(Error::Internal)?;
        let d = self.slot_mut(dst)?;
        let mut rights = cap.rights.intersect(mask);
        if minting {
            // A badged capability is one handed to someone else.
            rights = rights.without(Rights::REVOKE);
        }
        d.cap = Some(Cap {
            rights,
            badge,
            // A copy of a bound capability is bound the same way.
            bound: bind.or(cap.bound),
            // And a copy of a ticket vouches for the same frame.
            ticket: ticket.or(cap.ticket),
            ..cap
        });
        d.born = born;
        d.depth = depth;
        self.link_first_child(src, dst)
    }

    /// Move the capability in `src` to the empty slot `dst`. Its place in the
    /// derivation tree and its mapping move with it. A capability with a
    /// revoke in progress on it cannot be moved.
    ///
    /// Constant-time.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `OccupiedSlot`, `RevokeInProgress`;
    /// `BadArgument` for a capability to untyped memory made at boot and a
    /// destination in a CNode that was not.
    pub fn move_cap(&mut self, src: SlotRef, dst: SlotRef) -> Result<(), Error> {
        self.validate(src)?;
        self.validate(dst)?;
        let s = *self.slot(src)?;
        if s.cap.is_none() || s.zombie {
            return Err(Error::EmptySlot);
        }
        if self.slot(dst)?.cap.is_some() {
            return Err(Error::OccupiedSlot);
        }
        // A capability to untyped memory with nothing above it in the
        // tree is one the kernel made at boot. It stays in a CNode the
        // kernel made at boot: in a CNode made from memory it could be
        // dropped by a destruction from other memory, and what was made
        // through it would be left with nothing above it, out of any
        // revoke's reach for good (review finding C-L1). Its holder
        // hands on an owner's copy instead.
        if s.prev.is_none()
            && s.cap.is_some_and(|c| c.kind == Kind::Untyped)
            && self.obj(dst.cnode)?.parent.is_some()
        {
            return Err(Error::BadArgument);
        }
        // A revoke belongs to the thread that is in the middle of it, by
        // the slot it named; the capability stays put until it is over.
        if s.revoking {
            return Err(Error::RevokeInProgress);
        }
        // Nothing is put into a CNode that a revoke is about to destroy.
        if self.blocked(dst.cnode)? {
            return Err(Error::RevokeInProgress);
        }
        // At most four links point at `src`: from whatever is before it,
        // from whatever is after it, and from its first and last child.
        if let Some(p) = s.prev {
            let p = self.slot_mut(p)?;
            if s.prev_is_parent {
                p.first_child = Some(dst);
            } else {
                p.next = Some(dst);
            }
        }
        if let Some(n) = s.next {
            let n = self.slot_mut(n)?;
            if s.next_is_parent {
                n.last_child = Some(dst);
            } else {
                n.prev = Some(dst);
            }
        }
        if let Some(c) = s.first_child {
            self.slot_mut(c)?.prev = Some(dst);
        }
        if let Some(c) = s.last_child {
            self.slot_mut(c)?.next = Some(dst);
        }
        // And the two ends of an executable mapping name each other.
        if let Some(g) = s.mapping.and_then(|m| m.via) {
            self.slot_mut(g)?.runs = Some(dst);
        }
        if let Some(f) = s.runs {
            if let Some(m) = self.slot_mut(f)?.mapping.as_mut() {
                m.via = Some(dst);
            }
        }
        *self.slot_mut(dst)? = s;
        *self.slot_mut(src)? = Slot::EMPTY;
        Ok(())
    }

    /// Remove the capability in `slot`. Copies made from it pass to its
    /// parent. Two cases delete what is beneath it instead: a revoke of
    /// `slot` is in progress, or the capability names an untyped object
    /// (what was made through an untyped capability goes with it; until the
    /// delete is finished nothing can be derived from that untyped object).
    /// If it was the last capability to its object, the object is
    /// destroyed. Destroying a CNode removes every capability in it; that
    /// work is done by this call and charged to this caller, and until it
    /// is finished the slot stays occupied by a zombie.
    ///
    /// Deleting an empty slot succeeds, so a preempted delete can simply be
    /// called again.
    ///
    /// # Errors
    /// `InvalidSlot`.
    pub fn delete(&mut self, slot: SlotRef, budget: u32) -> Result<Progress, Error> {
        let mut b = Budget::new(budget);
        finish(self.delete_inner(slot, &mut b))
    }

    fn delete_inner(&mut self, slot: SlotRef, budget: &mut Budget) -> Result<(), Halt> {
        self.validate_resume(slot)?;
        self.remove_slot(slot, budget)
    }

    /// Delete every capability derived from the one in `slot`, and destroy
    /// every object left without a capability. `slot` itself keeps its
    /// capability, unless the revoke destroys the CNode that holds it.
    ///
    /// From the first call until the revoke is finished, nothing can be
    /// derived from the object, or from anything made from its memory, by
    /// anyone. So no descendant is ever added, and the revoke finishes in a
    /// number of steps bounded by what was there when it began, whatever
    /// other threads do in between. If the slot is removed by any path
    /// before then, what is left beneath it is deleted with it.
    ///
    /// Revokes may run above and below each other. One that is running
    /// higher up pulls capabilities up beneath itself as it goes, so a lower
    /// one can end while the higher one still holds some of what it was
    /// asked to remove; nothing can be derived from those, and the higher
    /// revoke removes them. A revoke left unfinished by a holder lower down
    /// never stops one from above.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, and `NoRights` without [`Rights::REVOKE`].
    pub fn revoke(&mut self, slot: SlotRef, budget: u32) -> Result<Progress, Error> {
        let mut b = Budget::new(budget);
        finish(self.revoke_inner(slot, &mut b))
    }

    fn revoke_inner(&mut self, slot: SlotRef, budget: &mut Budget) -> Result<(), Halt> {
        self.validate(slot)?;
        let s = *self.slot(slot)?;
        let cap = s.cap.filter(|_| !s.zombie).ok_or(Error::EmptySlot)?;
        if !cap.rights.contains(Rights::REVOKE) {
            return Err(Error::NoRights.into());
        }
        self.remove_descendants(slot, budget)?;
        // The slot is gone if the revoke destroyed the CNode holding it.
        let s = self.slot(slot)?;
        if s.cap.is_some() && !s.zombie {
            self.end_revoke(slot)?;
        }
        Ok(())
    }

    /// Give up a revoke that was begun on `slot` and not finished. What it
    /// already deleted stays deleted; what is left stays exactly where it
    /// was, because a revoke removes leaves first and moves nothing.
    ///
    /// Not a call a cell makes. The kernel does this when the thread that
    /// was in the middle of the revoke is suspended or destroyed, so that a
    /// thread that stops cannot keep the object's other holders from
    /// deriving. A thread that is merely preempted, or waiting for its
    /// budget, keeps its revoke: otherwise the cell being reclaimed could
    /// undo the work between the revoker's steps.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`.
    pub fn abort_revoke(&mut self, slot: SlotRef) -> Result<(), Error> {
        self.validate(slot)?;
        let s = self.slot(slot)?;
        if s.cap.is_none() || s.zombie {
            return Err(Error::EmptySlot);
        }
        self.end_revoke(slot)
    }

    /// Make `dsts.len()` new objects of `kind` from the untyped object named
    /// by the capability in `untyped`, and put a full-rights capability to
    /// each in the empty slots `dsts`. `size_bits` is the size of each new
    /// object for `Kind::Untyped` and must be 0 for the fixed-size kinds.
    ///
    /// Either every object is made or none is. Bounded by [`MAX_RETYPE`]; it
    /// never does anyone else's pending work.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `OccupiedSlot`, `WrongKind`, `NoRights`,
    /// `RevokeInProgress`, `BadArgument`, `NoMemory`, `NoObjects`.
    pub fn retype(
        &mut self,
        untyped: SlotRef,
        kind: Kind,
        size_bits: u8,
        dsts: &[SlotRef],
    ) -> Result<(), Error> {
        // The caller's loop. Every `Preempted` zeroed a whole step of
        // the untyped object, so the loop ends.
        while self.retype_step(untyped, kind, size_bits, dsts)? == Progress::Preempted {}
        Ok(())
    }

    /// One call of `Retype`: it zeroes at most one step of the untyped
    /// object's memory, and makes the objects if all they need is then
    /// zero. `Preempted` means only that more was zeroed; no object,
    /// header or capability exists yet, and the same call made again
    /// goes on from there, whoever makes it (kernel spec §3.4a).
    ///
    /// # Errors
    /// As [`State::retype`]. Every refusal comes before any zeroing.
    pub fn retype_step(
        &mut self,
        untyped: SlotRef,
        kind: Kind,
        size_bits: u8,
        dsts: &[SlotRef],
    ) -> Result<Progress, Error> {
        // Control objects are made at boot only, and a DMA domain needs
        // the IommuControl capability (`make_dma_domain`). Otherwise any
        // holder of untyped memory would have the authority they stand for.
        // An interrupt handler needs the IrqControl capability and a
        // device's (`issue_handler`).
        if kind.is_control() || kind == Kind::DmaDomain || kind == Kind::IrqHandler {
            return Err(Error::WrongKind);
        }
        self.retype_inner_step(untyped, kind, size_bits, dsts)
    }

    /// [`State::retype_step`] for a kind only the kernel's own calls
    /// make, repeated to its end.
    pub(crate) fn retype_inner(
        &mut self,
        untyped: SlotRef,
        kind: Kind,
        size_bits: u8,
        dsts: &[SlotRef],
    ) -> Result<(), Error> {
        while self.retype_inner_step(untyped, kind, size_bits, dsts)? == Progress::Preempted {}
        Ok(())
    }

    pub(crate) fn retype_inner_step(
        &mut self,
        untyped: SlotRef,
        kind: Kind,
        size_bits: u8,
        dsts: &[SlotRef],
    ) -> Result<Progress, Error> {
        self.validate(untyped)?;
        let us = *self.slot(untyped)?;
        let ucap = us.cap.filter(|_| !us.zombie).ok_or(Error::EmptySlot)?;
        if ucap.kind != Kind::Untyped {
            return Err(Error::WrongKind);
        }
        // Making objects is the owner's business: whoever can make them
        // can also take them back, and stops the other holders meanwhile.
        if !ucap.rights.contains(Rights::WRITE.union(Rights::REVOKE)) {
            return Err(Error::NoRights);
        }
        if self.blocked(ucap.obj)? {
            return Err(Error::RevokeInProgress);
        }
        let depth = us
            .depth
            .checked_add(1)
            .filter(|d| *d <= MAX_DEPTH)
            .ok_or(Error::TooDeep)?;
        let count = dsts.len();
        if count == 0 || count > MAX_RETYPE {
            return Err(Error::BadArgument);
        }
        let uo = *self.obj(ucap.obj)?;
        // Device memory becomes frames and nothing else. Anything else
        // would have the kernel keep its own state in a device's
        // registers: an object's content, or, for a smaller piece of
        // device memory, that piece's header (design review D-1).
        if uo.device && kind != Kind::Frame {
            return Err(Error::WrongKind);
        }
        let fixed = if kind == Kind::CNode {
            Some(self.cnode_bits)
        } else {
            kind.fixed_bits()
        };
        let bits = match fixed {
            // A frame is any power of two from one page up: one frame, one
            // seal and one ticket for a whole program segment (review
            // finding C8-1). 0 asks for the smallest.
            Some(_)
                if kind == Kind::Frame && (FRAME_BITS..=MAX_FRAME_BITS).contains(&size_bits) =>
            {
                size_bits
            }
            Some(fixed) if size_bits == 0 => fixed,
            Some(_) => return Err(Error::BadArgument),
            None if size_bits >= MIN_UNTYPED_BITS && size_bits < uo.bits => size_bits,
            None => return Err(Error::BadArgument),
        };
        // The placement arithmetic below is proved for objects no larger
        // than the untyped object; larger ones are refused here.
        if bits > uo.bits {
            return Err(Error::NoMemory);
        }

        // Where the new objects go: the first position at or after
        // everything already handed out that is a multiple of their size.
        // This arithmetic is proved in `columen/proofs/untyped.rs` (Verus);
        // keep the two in step (see `columen/TRUSTED.md`).
        let size = 1u64.checked_shl(u32::from(bits)).ok_or(Error::Internal)?;
        let limit = 1u64
            .checked_shl(u32::from(uo.bits))
            .and_then(|len| uo.base.checked_add(len))
            .ok_or(Error::Internal)?;
        let used_end = uo.base.checked_add(uo.watermark).ok_or(Error::Internal)?;
        let rem = used_end.checked_rem(size).ok_or(Error::Internal)?;
        let start = if rem == 0 {
            used_end
        } else {
            used_end
                .checked_sub(rem)
                .and_then(|down| down.checked_add(size))
                .ok_or(Error::NoMemory)?
        };
        let count_u64 = u64::try_from(count).map_err(|_| Error::Internal)?;
        let total = size.checked_mul(count_u64).ok_or(Error::NoMemory)?;
        // Each new object's header comes from the far end of the same
        // untyped object, below the headers already there; a device
        // frame has none. The objects must end where the headers begin,
        // or before.
        let header = if uo.device {
            0
        } else {
            1u64.checked_shl(u32::from(HEADER_BITS))
                .ok_or(Error::Internal)?
        };
        let headers = uo
            .headers
            .checked_add(header.checked_mul(count_u64).ok_or(Error::Internal)?)
            .ok_or(Error::Internal)?;
        let Some(room) = limit.checked_sub(headers).filter(|r| *r >= uo.base) else {
            return Err(Error::NoMemory);
        };
        if start > room || total > room.checked_sub(start).ok_or(Error::Internal)? {
            return Err(Error::NoMemory);
        }
        let end = start.checked_add(total).ok_or(Error::Internal)?;
        // All of it is zeroed in this call, so one call makes at most one
        // large page's worth of objects. (Device frames are not zeroed;
        // the bound is kept for them all the same.)
        if kind != Kind::Untyped && total > 1u64 << MAX_FRAME_BITS {
            return Err(Error::BadArgument);
        }

        // Destinations: valid, empty and distinct.
        for (i, d) in dsts.iter().enumerate() {
            self.validate(*d)?;
            if self.slot(*d)?.cap.is_some() {
                return Err(Error::OccupiedSlot);
            }
            if self.blocked(d.cnode)? {
                return Err(Error::RevokeInProgress);
            }
            if dsts.iter().take(i).any(|earlier| earlier == d) {
                return Err(Error::BadArgument);
            }
        }

        // Free object-table entries, found before anything is changed.
        let mut ids = [ObjId(0); MAX_RETYPE];
        let mut found = 0usize;
        for (i, o) in self.objs.iter().enumerate() {
            if found == count {
                break;
            }
            if o.kind.is_none() {
                let id = u16::try_from(i).map_err(|_| Error::Internal)?;
                *ids.get_mut(found).ok_or(Error::Internal)? = ObjId(id);
                found = found.checked_add(1).ok_or(Error::Internal)?;
            }
        }
        if found < count {
            return Err(Error::NoObjects);
        }

        // Zeroing, one step of it. Everything above is a refusal and
        // came first; what is zeroed here stays zeroed whatever becomes
        // of this call, and is the untyped object's, not the caller's.
        // An untyped object made here is not zeroed, and device memory
        // never is.
        let end_at = end.checked_sub(uo.base).ok_or(Error::Internal)?;
        if kind != Kind::Untyped && !uo.device && uo.clean < end_at {
            let reach = uo
                .clean
                .checked_add(self.zero_step)
                .map_or(end_at, |r| r.min(end_at));
            self.obj_mut(ucap.obj)?.clean = reach;
            if reach < end_at {
                return Ok(Progress::Preempted);
            }
        }

        // Commit. Nothing below can fail while the invariants hold.
        let born = self.stamp()?;
        let mut base = start;
        for (d, id) in dsts.iter().zip(ids.iter()) {
            *self.obj_mut(*id)? = Obj {
                kind: Some(kind),
                base,
                bits,
                parent: Some(ucap.obj),
                caps: 1,
                born,
                // The kernel zeroes every object it makes, here. An
                // untyped object is only a range to make objects from,
                // and the kernel does not write to a device's memory.
                zeroed: kind != Kind::Untyped && !uo.device,
                device: uo.device,
                ..Obj::FREE
            };
            let slot = self.slot_mut(*d)?;
            slot.cap = Some(Cap {
                obj: *id,
                kind,
                rights: Rights::ALL,
                badge: 0,
                bound: None,
                ticket: None,
            });
            slot.born = born;
            slot.depth = depth;
            self.link_first_child(untyped, *d)?;
            base = base.checked_add(size).ok_or(Error::Internal)?;
        }
        let made = u32::try_from(count).map_err(|_| Error::Internal)?;
        let u = self.obj_mut(ucap.obj)?;
        u.children = u.children.checked_add(made).ok_or(Error::Internal)?;
        u.watermark = end_at;
        // Nothing below the watermark counts as clean. (A smaller
        // untyped object was not zeroed, and starts with nothing clean.)
        // Nor does anything where the new headers now are: memory
        // zeroed ahead for a larger object can reach up to there.
        if !uo.device {
            let floor = room.checked_sub(uo.base).ok_or(Error::Internal)?;
            u.clean = u.clean.min(floor).max(end_at);
        }
        u.headers = headers;
        Ok(Progress::Done)
    }
}
