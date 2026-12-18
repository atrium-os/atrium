//! The capability operations of kernel spec §4.2, as far as this model goes.

use crate::state::{
    Budget, Cap, Error, Halt, Kind, Obj, ObjId, Progress, Rights, SlotRef, State, MAX_RETYPE,
    MIN_UNTYPED_BITS,
};

/// Turn an internal stop into the public result.
fn finish(r: Result<(), Halt>) -> Result<Progress, Error> {
    match r {
        Ok(()) => Ok(Progress::Done),
        Err(Halt::Preempted) => Ok(Progress::Preempted),
        Err(Halt::Fault(e)) => Err(e),
    }
}

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// Finish any pending destruction.
    ///
    /// # Errors
    /// Only `Internal`.
    pub fn settle(&mut self, budget: u32) -> Result<Progress, Error> {
        let mut b = Budget::new(budget);
        finish(self.drain(&mut b))
    }

    /// Copy the capability in `src` to the empty slot `dst`, keeping only the
    /// rights also in `mask`. The copy becomes a child of `src`.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `OccupiedSlot`, `RevokeInProgress`.
    pub fn copy(
        &mut self,
        src: SlotRef,
        dst: SlotRef,
        mask: Rights,
        budget: u32,
    ) -> Result<Progress, Error> {
        let mut b = Budget::new(budget);
        finish(self.derive(src, dst, mask, None, &mut b))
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
        budget: u32,
    ) -> Result<Progress, Error> {
        let mut b = Budget::new(budget);
        finish(self.derive(src, dst, mask, Some(badge), &mut b))
    }

    fn derive(
        &mut self,
        src: SlotRef,
        dst: SlotRef,
        mask: Rights,
        badge: Option<u64>,
        budget: &mut Budget,
    ) -> Result<(), Halt> {
        self.drain(budget)?;
        self.validate(src)?;
        self.validate(dst)?;
        let s = *self.slot(src)?;
        let cap = s.cap.ok_or(Error::EmptySlot)?;
        if s.revoking {
            return Err(Error::RevokeInProgress.into());
        }
        if self.slot(dst)?.cap.is_some() {
            return Err(Error::OccupiedSlot.into());
        }
        let badge = match badge {
            None => cap.badge,
            Some(0) => return Err(Error::BadArgument.into()),
            Some(_) if !cap.kind.badgeable() || cap.badge != 0 => {
                return Err(Error::NotBadgeable.into())
            }
            Some(b) => b,
        };
        let o = self.obj_mut(cap.obj)?;
        o.caps = o.caps.checked_add(1).ok_or(Error::Internal)?;
        self.slot_mut(dst)?.cap = Some(Cap {
            rights: cap.rights.intersect(mask),
            badge,
            ..cap
        });
        self.link_first_child(src, dst)?;
        Ok(())
    }

    /// Move the capability in `src` to the empty slot `dst`. Its place in the
    /// derivation tree, and a revoke in progress on it, move with it.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `OccupiedSlot`.
    pub fn move_cap(&mut self, src: SlotRef, dst: SlotRef, budget: u32) -> Result<Progress, Error> {
        let mut b = Budget::new(budget);
        finish(self.move_inner(src, dst, &mut b))
    }

    fn move_inner(&mut self, src: SlotRef, dst: SlotRef, budget: &mut Budget) -> Result<(), Halt> {
        self.drain(budget)?;
        self.validate(src)?;
        self.validate(dst)?;
        let s = *self.slot(src)?;
        if s.cap.is_none() {
            return Err(Error::EmptySlot.into());
        }
        if self.slot(dst)?.cap.is_some() {
            return Err(Error::OccupiedSlot.into());
        }
        // Exactly three neighbours point at `src`: whatever is before it,
        // its next sibling, and its first child.
        if let Some(p) = s.prev {
            let p = self.slot_mut(p)?;
            if s.prev_is_parent {
                p.first_child = Some(dst);
            } else {
                p.next = Some(dst);
            }
        }
        if let Some(n) = s.next {
            self.slot_mut(n)?.prev = Some(dst);
        }
        if let Some(c) = s.first_child {
            self.slot_mut(c)?.prev = Some(dst);
        }
        *self.slot_mut(dst)? = s;
        *self.slot_mut(src)? = crate::state::Slot::EMPTY;
        Ok(())
    }

    /// Remove the capability in `slot`. Its children pass to its parent,
    /// unless a revoke of `slot` is in progress, in which case they are
    /// deleted. If it was the last capability to its object, the object is
    /// destroyed; destroying a CNode removes every capability in it.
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
        self.drain(budget)?;
        self.validate(slot)?;
        self.remove_slot(slot, budget)?;
        self.drain(budget)
    }

    /// Delete every capability derived from the one in `slot`, and destroy
    /// every object left without a capability. `slot` itself keeps its
    /// capability, unless the revoke destroys the CNode that holds it.
    ///
    /// When this returns `Done`, every slot that was a descendant of `slot`
    /// when the revoke began has been emptied. If it returns `Preempted`,
    /// `slot` stays marked: nothing can be derived from it, and removing it
    /// by any path deletes what is left beneath it.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`.
    pub fn revoke(&mut self, slot: SlotRef, budget: u32) -> Result<Progress, Error> {
        let mut b = Budget::new(budget);
        finish(self.revoke_inner(slot, &mut b))
    }

    fn revoke_inner(&mut self, slot: SlotRef, budget: &mut Budget) -> Result<(), Halt> {
        self.drain(budget)?;
        self.validate(slot)?;
        {
            let s = self.slot_mut(slot)?;
            if s.cap.is_none() {
                return Err(Error::EmptySlot.into());
            }
            s.revoking = true;
        }
        loop {
            self.remove_descendants(slot, budget)?;
            // Destroying what just lost its last capability can remove more
            // capabilities, including `slot` itself if its CNode dies.
            self.drain(budget)?;
            let s = self.slot(slot)?;
            if s.cap.is_none() {
                return Ok(());
            }
            if s.first_child.is_none() {
                break;
            }
        }
        self.slot_mut(slot)?.revoking = false;
        Ok(())
    }

    /// Make `dsts.len()` new objects of `kind` from the untyped object named
    /// by the capability in `untyped`, and put a full-rights capability to
    /// each in the empty slots `dsts`. `size_bits` is the size of each new
    /// object for `Kind::Untyped` and must be 0 for the fixed-size kinds.
    ///
    /// Either every object is made or none is.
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
        budget: u32,
    ) -> Result<Progress, Error> {
        let mut b = Budget::new(budget);
        finish(self.retype_inner(untyped, kind, size_bits, dsts, &mut b))
    }

    fn retype_inner(
        &mut self,
        untyped: SlotRef,
        kind: Kind,
        size_bits: u8,
        dsts: &[SlotRef],
        budget: &mut Budget,
    ) -> Result<(), Halt> {
        self.drain(budget)?;
        self.validate(untyped)?;
        let us = *self.slot(untyped)?;
        let ucap = us.cap.ok_or(Error::EmptySlot)?;
        if ucap.kind != Kind::Untyped {
            return Err(Error::WrongKind.into());
        }
        if !ucap.rights.contains(Rights::WRITE) {
            return Err(Error::NoRights.into());
        }
        if us.revoking {
            return Err(Error::RevokeInProgress.into());
        }
        let count = dsts.len();
        if count == 0 || count > MAX_RETYPE {
            return Err(Error::BadArgument.into());
        }
        let uo = *self.obj(ucap.obj)?;
        let bits = match kind.fixed_bits() {
            Some(fixed) if size_bits == 0 => fixed,
            Some(_) => return Err(Error::BadArgument.into()),
            None if size_bits >= MIN_UNTYPED_BITS && size_bits < uo.bits => size_bits,
            None => return Err(Error::BadArgument.into()),
        };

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
        if start > limit || total > limit.checked_sub(start).ok_or(Error::Internal)? {
            return Err(Error::NoMemory.into());
        }
        let end = start.checked_add(total).ok_or(Error::Internal)?;

        // Destinations: valid, empty and distinct.
        for (i, d) in dsts.iter().enumerate() {
            self.validate(*d)?;
            if self.slot(*d)?.cap.is_some() {
                return Err(Error::OccupiedSlot.into());
            }
            if dsts.iter().take(i).any(|earlier| earlier == d) {
                return Err(Error::BadArgument.into());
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
            return Err(Error::NoObjects.into());
        }

        // Commit. Nothing below can fail while the invariants hold.
        let mut base = start;
        for (d, id) in dsts.iter().zip(ids.iter()) {
            *self.obj_mut(*id)? = Obj {
                kind: Some(kind),
                base,
                bits,
                parent: Some(ucap.obj),
                caps: 1,
                ..Obj::FREE
            };
            self.slot_mut(*d)?.cap = Some(Cap {
                obj: *id,
                kind,
                rights: Rights::ALL,
                badge: 0,
            });
            self.link_first_child(untyped, *d)?;
            base = base.checked_add(size).ok_or(Error::Internal)?;
        }
        let made = u32::try_from(count).map_err(|_| Error::Internal)?;
        let u = self.obj_mut(ucap.obj)?;
        u.children = u.children.checked_add(made).ok_or(Error::Internal)?;
        u.watermark = end.checked_sub(uo.base).ok_or(Error::Internal)?;
        Ok(())
    }
}
