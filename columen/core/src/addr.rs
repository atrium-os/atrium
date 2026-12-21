//! Slot addresses: how a caller names a slot, and what the capability
//! it goes through must allow (kernel spec §4.2; model: `addr.rs`).
//!
//! A caller names a slot of its own root CNode, or a slot of a second
//! CNode through a capability to that CNode held in its root CNode. At
//! most two lookups, never a walk. The rights on that capability limit
//! what may be done to the second CNode:
//!
//! | what the call does with the slot | right needed on the CNode capability |
//! |---|---|
//! | uses or copies the capability found there | read |
//! | puts a capability there | write |
//! | takes a copy with the owner's right out of there | read and the owner's right |
//! | deletes the capability there | write |
//! | revokes through the capability there | read and write |
//! | moves the capability out of there | read and write |
//!
//! And for whatever has the same effect by another name: deleting a
//! capability that carries the owner's right needs what revoking
//! needs, and moving one out needs read, write and the owner's right.
//!
//! The caller's root CNode is given by its header here. Finding it for
//! a thread (the capability in the thread's own slot) comes with
//! threads, in step K3.

use crate::handle::Header;
use crate::kernel::{has, Kernel, Progress, SlotName, Stop, MAX_RETYPE};
use crate::mem::Mem;
use columen_abi::{Error, ObjectType, Rights, SlotAddr};

/// What a call does with a slot it names.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Reach {
    /// Use or copy the capability in the slot.
    Use,
    /// Put a capability into the slot.
    Place,
    /// Copy the capability in the slot, keeping the owner's right.
    Own,
    /// Delete the capability in the slot.
    Remove,
    /// Revoke through the capability in the slot.
    Revoke,
    /// Move the capability out of the slot.
    Take,
}

impl Reach {
    /// The rights a CNode capability must carry for this to be done to
    /// a slot reached through it.
    #[must_use]
    pub const fn needs(self) -> Rights {
        match self {
            Reach::Use => Rights::READ,
            Reach::Own => Rights::READ.union(Rights::REVOKE),
            Reach::Place | Reach::Remove => Rights::WRITE,
            Reach::Revoke | Reach::Take => Rights::READ.union(Rights::WRITE),
        }
    }
}

impl<M: Mem> Kernel<M> {
    /// The capability to the second CNode that `addr` goes through.
    fn via(&self, root: Header, via: u32) -> Result<crate::handle::CapWord, Stop> {
        let at = self.validate(SlotName {
            cnode: root,
            index: via,
        })?;
        let cap = self
            .cap(at)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if cap.kind != ObjectType::CNode {
            return Err(Error::WrongKind.into());
        }
        Ok(cap)
    }

    /// The slot that `addr` names for a caller whose root CNode is
    /// `root`, if the caller may do `reach` there.
    ///
    /// # Errors
    /// `InvalidSlot`; `EmptySlot` and `WrongKind` if the slot named by
    /// the address's first half does not hold a CNode capability;
    /// `NoRights` if that capability lacks a right `reach` needs.
    pub fn resolve(&self, root: Header, addr: SlotAddr, reach: Reach) -> Result<SlotName, Stop> {
        let Some(via) = addr.cnode() else {
            return Ok(SlotName {
                cnode: root,
                index: addr.index(),
            });
        };
        let cap = self.via(root, via)?;
        if !has(cap.rights, reach.needs()) {
            return Err(Error::NoRights.into());
        }
        Ok(SlotName {
            cnode: cap.object,
            index: addr.index(),
        })
    }

    /// Like [`Kernel::resolve`], for a call that removes the capability
    /// in the slot: if that capability carries the owner's right and
    /// is reached through a CNode capability, the CNode capability
    /// must carry `owner` as well.
    pub(crate) fn resolve_removal(
        &self,
        root: Header,
        addr: SlotAddr,
        reach: Reach,
        owner: Rights,
    ) -> Result<SlotName, Stop> {
        let name = self.resolve(root, addr, reach)?;
        let Some(via) = addr.cnode() else {
            return Ok(name);
        };
        let owned = match self.validate(name) {
            Ok(at) => self
                .cap(at)?
                .is_some_and(|c| !c.zombie && has(c.rights, Rights::REVOKE)),
            // Not a slot: the call itself says so.
            Err(Stop::Refused(_)) => false,
            Err(fault) => return Err(fault),
        };
        if owned && !has(self.via(root, via)?.rights, owner) {
            return Err(Error::NoRights.into());
        }
        Ok(name)
    }

    /// [`Kernel::copy`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `copy` and [`Kernel::resolve`].
    pub fn copy_at(
        &mut self,
        root: Header,
        src: SlotAddr,
        dst: SlotAddr,
        mask: Rights,
    ) -> Result<(), Stop> {
        let src = self.resolve(root, src, Reach::Use)?;
        let dst = self.resolve(root, dst, Reach::Place)?;
        self.copy(src, dst, mask)
    }

    /// [`Kernel::copy_owner`] as a caller with root CNode `root` makes
    /// it.
    ///
    /// # Errors
    /// As `copy_owner` and [`Kernel::resolve`].
    pub fn copy_owner_at(
        &mut self,
        root: Header,
        src: SlotAddr,
        dst: SlotAddr,
        mask: Rights,
    ) -> Result<(), Stop> {
        let src = self.resolve(root, src, Reach::Own)?;
        let dst = self.resolve(root, dst, Reach::Place)?;
        self.copy_owner(src, dst, mask)
    }

    /// [`Kernel::mint`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `mint` and [`Kernel::resolve`].
    pub fn mint_at(
        &mut self,
        root: Header,
        src: SlotAddr,
        dst: SlotAddr,
        mask: Rights,
        badge: u64,
    ) -> Result<(), Stop> {
        let src = self.resolve(root, src, Reach::Use)?;
        let dst = self.resolve(root, dst, Reach::Place)?;
        self.mint(src, dst, mask, badge)
    }

    /// [`Kernel::move_cap`] as a caller with root CNode `root` makes
    /// it.
    ///
    /// # Errors
    /// As `move_cap` and [`Kernel::resolve`].
    pub fn move_at(&mut self, root: Header, src: SlotAddr, dst: SlotAddr) -> Result<(), Stop> {
        let src = self.resolve_removal(
            root,
            src,
            Reach::Take,
            Reach::Take.needs().union(Reach::Own.needs()),
        )?;
        let dst = self.resolve(root, dst, Reach::Place)?;
        self.move_cap(src, dst)
    }

    /// [`Kernel::delete`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `delete` and [`Kernel::resolve`].
    pub fn delete_at(
        &mut self,
        root: Header,
        slot: SlotAddr,
        budget: u32,
    ) -> Result<Progress, Stop> {
        let slot = self.resolve_removal(root, slot, Reach::Remove, Reach::Revoke.needs())?;
        self.delete(slot, budget)
    }

    /// [`Kernel::revoke`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `revoke` and [`Kernel::resolve`].
    pub fn revoke_at(
        &mut self,
        root: Header,
        slot: SlotAddr,
        budget: u32,
    ) -> Result<Progress, Stop> {
        let slot = self.resolve(root, slot, Reach::Revoke)?;
        self.revoke(slot, budget)
    }

    /// [`Kernel::retype`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `retype` and [`Kernel::resolve`]; `BadArgument` for more
    /// than [`MAX_RETYPE`] destinations.
    pub fn retype_at(
        &mut self,
        root: Header,
        untyped: SlotAddr,
        kind: ObjectType,
        size_bits: u8,
        dsts: &[SlotAddr],
    ) -> Result<(), Stop> {
        let untyped = self.resolve(root, untyped, Reach::Use)?;
        let mut slots = [untyped; MAX_RETYPE];
        if dsts.len() > MAX_RETYPE {
            return Err(Error::BadArgument.into());
        }
        for (to, from) in slots.iter_mut().zip(dsts) {
            *to = self.resolve(root, *from, Reach::Place)?;
        }
        let slots = slots
            .get(..dsts.len())
            .ok_or(Stop::Refused(Error::BadArgument))?;
        self.retype(untyped, kind, size_bits, slots)
    }
}
