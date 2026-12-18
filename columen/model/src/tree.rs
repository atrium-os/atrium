//! The derivation tree and the constant-time steps that change it.
//!
//! Every function here touches a bounded number of slots, whatever the
//! shape of the tree. Operations that have more to do call these in a loop
//! and spend one unit of budget per call.

use crate::state::{Budget, Error, Halt, Kind, ObjId, SlotRef, State};

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// Make `child` the first child of `parent`. `child` must be unlinked.
    pub(crate) fn link_first_child(
        &mut self,
        parent: SlotRef,
        child: SlotRef,
    ) -> Result<(), Error> {
        let old_first = self.slot(parent)?.first_child;
        {
            let c = self.slot_mut(child)?;
            c.prev = Some(parent);
            c.prev_is_parent = true;
            c.next = old_first;
        }
        if let Some(f) = old_first {
            let f = self.slot_mut(f)?;
            f.prev = Some(child);
            f.prev_is_parent = false;
        }
        self.slot_mut(parent)?.first_child = Some(child);
        Ok(())
    }

    /// Make `node` the next sibling of `after`. `node` must be unlinked.
    /// If `after` has no parent, neither has `node` afterwards.
    pub(crate) fn link_after(&mut self, after: SlotRef, node: SlotRef) -> Result<(), Error> {
        let old_next = self.slot(after)?.next;
        {
            let n = self.slot_mut(node)?;
            n.prev = Some(after);
            n.prev_is_parent = false;
            n.next = old_next;
        }
        if let Some(x) = old_next {
            self.slot_mut(x)?.prev = Some(node);
        }
        self.slot_mut(after)?.next = Some(node);
        Ok(())
    }

    /// Take `node` out of its sibling list. Its own children stay attached
    /// to it.
    pub(crate) fn unlink(&mut self, node: SlotRef) -> Result<(), Error> {
        let (prev, prev_is_parent, next) = {
            let n = self.slot(node)?;
            (n.prev, n.prev_is_parent, n.next)
        };
        if let Some(p) = prev {
            let p = self.slot_mut(p)?;
            if prev_is_parent {
                p.first_child = next;
            } else {
                p.next = next;
            }
        }
        if let Some(x) = next {
            let x = self.slot_mut(x)?;
            x.prev = prev;
            x.prev_is_parent = prev_is_parent;
        }
        let n = self.slot_mut(node)?;
        n.prev = None;
        n.prev_is_parent = false;
        n.next = None;
        Ok(())
    }

    /// Queue an object whose last capability has just gone.
    fn push_dying(&mut self, id: ObjId) -> Result<(), Error> {
        let o = self.obj_mut(id)?;
        if o.dying {
            return Err(Error::Internal);
        }
        o.dying = true;
        o.scan = 0;
        let at = self.dying_len;
        *self.dying.get_mut(at).ok_or(Error::Internal)? = id;
        self.dying_len = at.checked_add(1).ok_or(Error::Internal)?;
        Ok(())
    }

    fn pop_dying(&mut self, expect: ObjId) -> Result<(), Error> {
        let top = self.dying_len.checked_sub(1).ok_or(Error::Internal)?;
        if self.dying.get(top) != Some(&expect) {
            return Err(Error::Internal);
        }
        self.dying_len = top;
        Ok(())
    }

    /// Empty a slot that has no children: unlink it, drop its capability,
    /// and queue the object if that was its last capability.
    fn clear_leaf(&mut self, node: SlotRef) -> Result<(), Error> {
        if self.slot(node)?.first_child.is_some() {
            return Err(Error::Internal);
        }
        self.unlink(node)?;
        let s = self.slot_mut(node)?;
        let cap = s.cap.take().ok_or(Error::Internal)?;
        s.revoking = false;
        let o = self.obj_mut(cap.obj)?;
        o.caps = o.caps.checked_sub(1).ok_or(Error::Internal)?;
        if o.caps == 0 {
            self.push_dying(cap.obj)?;
        }
        Ok(())
    }

    /// One step of emptying the subtree under `node`, which must have a
    /// child: either pull a grandchild up to be a child of `node`, or delete
    /// a childless child. Everything stays a descendant of `node` until it
    /// is deleted.
    fn revoke_step(&mut self, node: SlotRef) -> Result<(), Error> {
        let child = self.slot(node)?.first_child.ok_or(Error::Internal)?;
        match self.slot(child)?.first_child {
            Some(grandchild) => {
                self.unlink(grandchild)?;
                self.link_first_child(node, grandchild)
            }
            None => self.clear_leaf(child),
        }
    }

    /// One step of handing `node`'s children to its parent: the first child
    /// becomes `node`'s next sibling.
    fn hoist_step(&mut self, node: SlotRef) -> Result<(), Error> {
        let child = self.slot(node)?.first_child.ok_or(Error::Internal)?;
        self.unlink(child)?;
        self.link_after(node, child)
    }

    /// Empty one slot, one step per unit of budget. Children go to the
    /// parent, unless the slot is being revoked, in which case they are
    /// deleted: a revoke that has started always completes.
    pub(crate) fn remove_slot(&mut self, node: SlotRef, budget: &mut Budget) -> Result<(), Halt> {
        loop {
            let (occupied, has_child, revoking) = {
                let s = self.slot(node)?;
                (s.cap.is_some(), s.first_child.is_some(), s.revoking)
            };
            if !occupied {
                return Ok(());
            }
            budget.tick()?;
            if !has_child {
                self.clear_leaf(node)?;
                return Ok(());
            }
            if revoking {
                self.revoke_step(node)?;
            } else {
                self.hoist_step(node)?;
            }
        }
    }

    /// Delete every descendant of `node`, one step per unit of budget.
    pub(crate) fn remove_descendants(
        &mut self,
        node: SlotRef,
        budget: &mut Budget,
    ) -> Result<(), Halt> {
        loop {
            let s = self.slot(node)?;
            if s.cap.is_none() || s.first_child.is_none() {
                return Ok(());
            }
            budget.tick()?;
            self.revoke_step(node)?;
        }
    }

    /// Release an object that has no capabilities and no children, and give
    /// its memory back to the untyped object it came from.
    fn free_object(&mut self, id: ObjId) -> Result<(), Error> {
        let o = *self.obj(id)?;
        if o.caps != 0 || o.children != 0 || o.kind.is_none() {
            return Err(Error::Internal);
        }
        *self.obj_mut(id)? = crate::state::Obj::FREE;
        if let Some(parent) = o.parent {
            let p = self.obj_mut(parent)?;
            p.children = p.children.checked_sub(1).ok_or(Error::Internal)?;
            if p.children == 0 {
                p.watermark = 0;
                // An untyped object nobody can name any more was being kept
                // only because objects made from it were alive.
                if p.caps == 0 && !p.dying {
                    self.push_dying(parent)?;
                }
            }
        }
        Ok(())
    }

    /// Finish destroying queued objects, one step per unit of budget.
    pub(crate) fn drain(&mut self, budget: &mut Budget) -> Result<(), Halt> {
        loop {
            let Some(top_at) = self.dying_len.checked_sub(1) else {
                return Ok(());
            };
            let top = *self.dying.get(top_at).ok_or(Error::Internal)?;
            let o = *self.obj(top)?;
            match o.kind {
                Some(Kind::CNode) if usize::from(o.scan) < CN => {
                    let slot = SlotRef {
                        cnode: top,
                        index: o.scan,
                    };
                    if self.slot(slot)?.cap.is_some() {
                        // May queue further objects; they are handled first.
                        self.remove_slot(slot, budget)?;
                    } else {
                        budget.tick()?;
                        self.obj_mut(top)?.scan = o.scan.checked_add(1).ok_or(Error::Internal)?;
                    }
                }
                Some(Kind::Untyped) if o.children > 0 => {
                    // Still holds live objects: set it aside. `free_object`
                    // queues it again when the last of them goes.
                    budget.tick()?;
                    self.pop_dying(top)?;
                    self.obj_mut(top)?.dying = false;
                }
                Some(_) => {
                    budget.tick()?;
                    self.pop_dying(top)?;
                    self.free_object(top)?;
                }
                None => return Err(Halt::Fault(Error::Internal)),
            }
        }
    }
}
