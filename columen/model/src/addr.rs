//! Slot addresses: how a caller names a slot, and what the capability it
//! goes through must allow (kernel spec §4.2, review finding C16-1).
//!
//! The operations of the model take a [`SlotRef`], a CNode object and an
//! index, as if every caller could reach every CNode. A real caller
//! cannot: it names a slot of its own root CNode, or a slot of a second
//! CNode through a capability to that CNode held in its root CNode. That
//! capability's rights limit what may be done to the second CNode:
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
//! Revoking is using the capability's owner's right, and reaches every
//! copy made from it in every CNode: a holder who may only put things
//! into a CNode must not be able to do that with what others put there.
//! An owner's copy lets its holder revoke; out of a CNode that many may
//! read (a directory of services) only the CNode's owner takes one.
//!
//! The same holds for whatever has the same effect by another name.
//! Deleting a capability that carries the owner's right can take back
//! what was made through it, or give up a revoke in progress on it: it
//! needs what revoking needs. Moving such a capability out is taking an
//! owner's copy: it needs read, write and the owner's right. A
//! capability without the owner's right is deleted with write alone,
//! even if it is the last one to its object; whoever put it there gave
//! it away.
//!
//! Moving out is taking away and getting: with the write right alone a
//! holder could otherwise move out of a CNode what it is not allowed to
//! copy out of it.
//!
//! The caller's own root CNode is named by object here. A thread's root
//! CNode is the one the capability in its own slot names
//! (`Thread.SetRoot`, `threads.rs`), and the calls a thread waits in
//! (`wait.rs`) start from that; the calls here stand for a caller whose
//! root the kernel has already found.

use crate::state::{Error, Kind, ObjId, Progress, Rights, SlotRef, State, MAX_RETYPE};

/// A slot as a caller names it: an index in the caller's root CNode, or an
/// index in the CNode that a capability in the root CNode names.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SlotAddr {
    /// Index in the root CNode of the capability to the CNode that holds
    /// the slot; `None` when the slot is in the root CNode itself.
    pub via: Option<u16>,
    /// Index of the slot in its CNode.
    pub index: u16,
}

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
    /// The rights a CNode capability must carry for this to be done to a
    /// slot reached through it.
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

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// The slot that `addr` names for a caller whose root CNode is `root`,
    /// if the caller may do `reach` there. At most two lookups, never a
    /// walk.
    ///
    /// # Errors
    /// `InvalidSlot`; `EmptySlot` and `WrongKind` if the slot named by
    /// `addr.via` does not hold a CNode capability; `NoRights` if that
    /// capability lacks a right `reach` needs.
    pub fn resolve(&self, root: ObjId, addr: SlotAddr, reach: Reach) -> Result<SlotRef, Error> {
        let Some(via) = addr.via else {
            return Ok(SlotRef {
                cnode: root,
                index: addr.index,
            });
        };
        let cap = self
            .cap(SlotRef {
                cnode: root,
                index: via,
            })?
            .ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::CNode {
            return Err(Error::WrongKind);
        }
        if !cap.rights.contains(reach.needs()) {
            return Err(Error::NoRights);
        }
        Ok(SlotRef {
            cnode: cap.obj,
            index: addr.index,
        })
    }

    /// Like [`State::resolve`], for a call that removes the capability in
    /// the slot: if that capability carries the owner's right and is
    /// reached through a CNode capability, the CNode capability must
    /// carry `owner` as well.
    pub(crate) fn resolve_removal(
        &self,
        root: ObjId,
        addr: SlotAddr,
        reach: Reach,
        owner: Rights,
    ) -> Result<SlotRef, Error> {
        let slot = self.resolve(root, addr, reach)?;
        let Some(via) = addr.via else {
            return Ok(slot);
        };
        let owned = self
            .cap(slot)
            .ok()
            .flatten()
            .is_some_and(|c| c.rights.contains(Rights::REVOKE));
        if owned {
            let cnode = self
                .cap(SlotRef {
                    cnode: root,
                    index: via,
                })?
                .ok_or(Error::EmptySlot)?;
            if !cnode.rights.contains(owner) {
                return Err(Error::NoRights);
            }
        }
        Ok(slot)
    }

    /// [`State::copy`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `copy` and [`State::resolve`].
    pub fn copy_at(
        &mut self,
        root: ObjId,
        src: SlotAddr,
        dst: SlotAddr,
        mask: Rights,
    ) -> Result<(), Error> {
        let src = self.resolve(root, src, Reach::Use)?;
        let dst = self.resolve(root, dst, Reach::Place)?;
        self.copy(src, dst, mask)
    }

    /// [`State::copy_owner`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `copy_owner` and [`State::resolve`].
    pub fn copy_owner_at(
        &mut self,
        root: ObjId,
        src: SlotAddr,
        dst: SlotAddr,
        mask: Rights,
    ) -> Result<(), Error> {
        let src = self.resolve(root, src, Reach::Own)?;
        let dst = self.resolve(root, dst, Reach::Place)?;
        self.copy_owner(src, dst, mask)
    }

    /// [`State::mint`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `mint` and [`State::resolve`].
    pub fn mint_at(
        &mut self,
        root: ObjId,
        src: SlotAddr,
        dst: SlotAddr,
        mask: Rights,
        badge: u64,
    ) -> Result<(), Error> {
        let src = self.resolve(root, src, Reach::Use)?;
        let dst = self.resolve(root, dst, Reach::Place)?;
        self.mint(src, dst, mask, badge)
    }

    /// [`State::move_cap`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `move_cap` and [`State::resolve`].
    pub fn move_at(&mut self, root: ObjId, src: SlotAddr, dst: SlotAddr) -> Result<(), Error> {
        let src = self.resolve_removal(
            root,
            src,
            Reach::Take,
            Reach::Take.needs().union(Reach::Own.needs()),
        )?;
        let dst = self.resolve(root, dst, Reach::Place)?;
        self.move_cap(src, dst)
    }

    /// [`State::delete`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `delete` and [`State::resolve`].
    pub fn delete_at(
        &mut self,
        root: ObjId,
        slot: SlotAddr,
        budget: u32,
    ) -> Result<Progress, Error> {
        let slot = self.resolve_removal(root, slot, Reach::Remove, Reach::Revoke.needs())?;
        self.delete(slot, budget)
    }

    /// [`State::revoke`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `revoke` and [`State::resolve`].
    pub fn revoke_at(
        &mut self,
        root: ObjId,
        slot: SlotAddr,
        budget: u32,
    ) -> Result<Progress, Error> {
        let slot = self.resolve(root, slot, Reach::Revoke)?;
        self.revoke(slot, budget)
    }

    /// [`State::retype`] as a caller with root CNode `root` makes it.
    ///
    /// # Errors
    /// As `retype` and [`State::resolve`]; `BadArgument` for more than
    /// [`MAX_RETYPE`] destinations.
    pub fn retype_at(
        &mut self,
        root: ObjId,
        untyped: SlotAddr,
        kind: Kind,
        size_bits: u8,
        dsts: &[SlotAddr],
    ) -> Result<(), Error> {
        while self.retype_at_step(root, untyped, kind, size_bits, dsts)? == Progress::Preempted {}
        Ok(())
    }

    /// One call of [`State::retype_at`], as [`State::retype_step`] is
    /// one of `retype`.
    ///
    /// # Errors
    /// As `retype_at`.
    pub fn retype_at_step(
        &mut self,
        root: ObjId,
        untyped: SlotAddr,
        kind: Kind,
        size_bits: u8,
        dsts: &[SlotAddr],
    ) -> Result<Progress, Error> {
        let untyped = self.resolve(root, untyped, Reach::Use)?;
        let mut slots = [SlotRef {
            cnode: root,
            index: 0,
        }; MAX_RETYPE];
        if dsts.len() > MAX_RETYPE {
            return Err(Error::BadArgument);
        }
        for (to, from) in slots.iter_mut().zip(dsts) {
            *to = self.resolve(root, *from, Reach::Place)?;
        }
        let slots = slots.get(..dsts.len()).ok_or(Error::Internal)?;
        self.retype_step(untyped, kind, size_bits, slots)
    }
}
