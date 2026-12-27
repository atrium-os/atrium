//! The derivation tree and the constant-time steps that change it.
//!
//! Every function here touches a bounded number of slots and objects,
//! whatever the shape of the tree. That needs two things of the links: a
//! slot never stores its parent (or moving a slot would have to visit all
//! its children), and a slot knows both ends of its list of children (or
//! handing them to its parent would have to walk the list). So the first
//! child's `prev` and the last child's `next` both point at the parent,
//! each with a bit that says so. Operations that have more to do call
//! these in a loop and spend one unit of budget per call.
//!
//! **Destruction.** When the last capability to a CNode is removed, the
//! CNode cannot simply vanish: it may hold capabilities, each of which has
//! to be removed first. The slot keeps the capability as a *zombie* and the
//! CNode becomes the *root* of a destruction. The work is done only by
//! whoever acts on that slot: its deleter, or a revoke higher up the tree.
//! Nobody else is ever made to pay for it. A dying CNode found inside
//! another dying CNode gives up its slot and joins that destruction as a
//! *member*, on a list threaded through the objects, so that resuming is
//! O(1) however deeply CNodes were nested.
//!
//! Two other kinds of object are destroyed the same way. An endpoint
//! with threads waiting has no slots but a thread to wake in each step.
//! A thread has a few slots of its own, and one may hold the last
//! capability to its root CNode or to its fault endpoint, or the zombie
//! of either: such a thread is a root or a member like a small CNode, and
//! what its slots hold joins the same destruction.

use crate::state::{
    Budget, Cap, Error, Halt, Kind, Obj, ObjId, Rights, Slot, SlotRef, State, MAX_DEPTH,
    MAX_UNTYPED_BITS, PARK,
};
use crate::threads::THREAD_SLOTS;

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
            // An only child is also the last one, and points back up.
            c.next = Some(old_first.unwrap_or(parent));
            c.next_is_parent = old_first.is_none();
        }
        if let Some(f) = old_first {
            let f = self.slot_mut(f)?;
            f.prev = Some(child);
            f.prev_is_parent = false;
        } else {
            self.slot_mut(parent)?.last_child = Some(child);
        }
        self.slot_mut(parent)?.first_child = Some(child);
        Ok(())
    }

    /// Make `node` the next sibling of `after`. `node` must be unlinked.
    /// If `after` has no parent, neither has `node` afterwards.
    pub(crate) fn link_after(&mut self, after: SlotRef, node: SlotRef) -> Result<(), Error> {
        let (old_next, to_parent) = {
            let a = self.slot(after)?;
            (a.next, a.next_is_parent)
        };
        {
            let n = self.slot_mut(node)?;
            n.prev = Some(after);
            n.prev_is_parent = false;
            n.next = old_next;
            n.next_is_parent = to_parent;
        }
        if let Some(x) = old_next {
            let x = self.slot_mut(x)?;
            if to_parent {
                x.last_child = Some(node);
            } else {
                x.prev = Some(node);
            }
        }
        let a = self.slot_mut(after)?;
        a.next = Some(node);
        a.next_is_parent = false;
        Ok(())
    }

    /// Take `node` out of its sibling list. Its own children stay attached
    /// to it.
    pub(crate) fn unlink(&mut self, node: SlotRef) -> Result<(), Error> {
        let n = *self.slot(node)?;
        if let Some(p) = n.prev {
            let p = self.slot_mut(p)?;
            if n.prev_is_parent {
                p.first_child = if n.next_is_parent { None } else { n.next };
            } else {
                p.next = n.next;
                p.next_is_parent = n.next_is_parent;
            }
        }
        if let Some(x) = n.next {
            let x = self.slot_mut(x)?;
            if n.next_is_parent {
                x.last_child = if n.prev_is_parent { None } else { n.prev };
            } else {
                x.prev = n.prev;
                x.prev_is_parent = n.prev_is_parent;
            }
        }
        let n = self.slot_mut(node)?;
        n.prev = None;
        n.prev_is_parent = false;
        n.next = None;
        n.next_is_parent = false;
        Ok(())
    }

    /// Hand all of `node`'s children to its parent at once: the whole list
    /// of children is put right after `node` among its siblings. Constant
    /// time whatever the number of children, because a slot knows both ends
    /// of its list of children.
    fn hoist_children(&mut self, node: SlotRef) -> Result<(), Error> {
        let n = *self.slot(node)?;
        let (Some(first), Some(last)) = (n.first_child, n.last_child) else {
            return Err(Error::Internal);
        };
        {
            let f = self.slot_mut(first)?;
            f.prev = Some(node);
            f.prev_is_parent = false;
        }
        {
            let l = self.slot_mut(last)?;
            l.next = n.next;
            l.next_is_parent = n.next_is_parent;
        }
        if let Some(x) = n.next {
            let x = self.slot_mut(x)?;
            if n.next_is_parent {
                x.last_child = Some(last);
            } else {
                x.prev = Some(last);
            }
        }
        let n = self.slot_mut(node)?;
        n.next = Some(first);
        n.next_is_parent = false;
        n.first_child = None;
        n.last_child = None;
        Ok(())
    }

    /// End the revoke in progress on `node`, if there is one.
    pub(crate) fn end_revoke(&mut self, node: SlotRef) -> Result<(), Error> {
        let s = self.slot_mut(node)?;
        if !s.revoking {
            return Ok(());
        }
        s.revoking = false;
        s.mark = 0;
        let revoker = s.revoker.take();
        let cap = s.cap.ok_or(Error::Internal)?;
        let home = self.revoke_home(cap.obj)?;
        let o = self.obj_mut(home)?;
        o.revokes = o.revokes.checked_sub(1).ok_or(Error::Internal)?;
        // The thread whose revoke it was has none now.
        if let Some((thread, born)) = revoker {
            let t = self.obj_mut(thread)?;
            if t.kind != Some(Kind::Thread) || t.born != born || t.revoking != Some(node) {
                return Err(Error::Internal);
            }
            t.revoking = None;
        }
        Ok(())
    }

    /// Unlink a childless slot and take its capability out. The object's
    /// capability count is the caller's business.
    fn vacate(&mut self, node: SlotRef) -> Result<Cap, Error> {
        if self.slot(node)?.first_child.is_some() {
            return Err(Error::Internal);
        }
        self.end_revoke(node)?;
        self.bereave(node)?;
        self.unbuffer(node)?;
        // A mapping goes with the capability it was made through, and an
        // executable one also with the ticket or grant that allowed it.
        if let Some(frame) = self.slot(node)?.runs {
            self.drop_mapping(frame)?;
        }
        self.drop_mapping(node)?;
        self.unlink(node)?;
        let s = self.slot_mut(node)?;
        let cap = s.cap.ok_or(Error::Internal)?;
        *s = Slot::EMPTY;
        Ok(cap)
    }

    /// The slot just emptied, or turned into a zombie, may be one of a
    /// thread's own. A thread that loses its address space or its root
    /// CNode can finish neither a revoke nor a wait: both end here.
    ///
    /// Or one of an interrupt handler's own: without its copy of the
    /// device's capability it is bound to nothing, for good, and
    /// without its copy of the notification's it delivers nothing.
    fn bereave(&mut self, node: SlotRef) -> Result<(), Error> {
        let holder = node.cnode;
        match self.obj(holder)?.kind {
            // Without its root or its space a thread neither finishes
            // a revoke nor waits. Without its buffer it does both: what
            // it then cannot send or take is judged where it is met
            // (kernel spec §6.1.3).
            Some(Kind::Thread) if node == Self::buffer_slot(holder) => {}
            // Without its fault endpoint a fault that waits there to be
            // heard is no longer reported there: the thread runs its
            // instruction again. One a handler holds is answered.
            Some(Kind::Thread) if node == Self::fault_slot(holder) => {
                if matches!(
                    self.obj(holder)?.wait,
                    Some(crate::Wait::Calling { fault: true, .. })
                ) {
                    self.cancel_wait(holder, Error::Cancelled)?;
                }
            }
            // Without its bound notification a receive that listens
            // there ends as a wait there does when the notification is
            // gone; nothing else does.
            Some(Kind::Thread) if node == Self::bound_slot(holder) => {
                if matches!(
                    self.obj(holder)?.wait,
                    Some(crate::Wait::Receiving { also: Some(_), .. })
                ) {
                    self.cancel_wait(holder, Error::PeerGone)?;
                }
            }
            Some(Kind::Thread) => {
                self.give_up(holder)?;
                self.cancel_wait(holder, Error::Cancelled)?;
            }
            Some(Kind::IrqHandler) => self.handler_lost(node)?,
            _ => {}
        }
        Ok(())
    }

    /// Release an object nothing names any more, and give its memory back.
    /// An untyped object that was kept only because objects made from it
    /// were alive is released with the last of them, so this walks up the
    /// chain of untyped parents, which is bounded.
    fn release(&mut self, id: ObjId) -> Result<(), Error> {
        let mut at = id;
        // Each step goes to a different object, the parent, so the number of
        // objects bounds the walk.
        for _ in 0..OBJS {
            let o = *self.obj(at)?;
            if o.kind.is_none() || o.caps != 0 || o.children != 0 || o.revokes != 0 || o.dying {
                return Err(Error::Internal);
            }
            *self.obj_mut(at)? = Obj::FREE;
            let Some(parent) = o.parent else {
                return Ok(());
            };
            let p = self.obj_mut(parent)?;
            p.children = p.children.checked_sub(1).ok_or(Error::Internal)?;
            if p.children != 0 {
                return Ok(());
            }
            p.watermark = 0;
            // What was handed out held objects: none of it is clean.
            p.clean = 0;
            p.headers = 0;
            p.adrift = false;
            if p.caps != 0 {
                return Ok(());
            }
            at = parent;
        }
        Err(Error::Internal)
    }

    /// The object with its destruction state cleared.
    fn settled(o: &Obj) -> Obj {
        Obj {
            dying: false,
            parked: false,
            scan: 0,
            zombie_slot: None,
            head: None,
            tail: None,
            next: None,
            husk: None,
            ..*o
        }
    }

    /// Release an emptied member of a destruction.
    fn release_member(&mut self, id: ObjId) -> Result<(), Error> {
        *self.obj_mut(id)? = Self::settled(self.obj(id)?);
        // A thread some core has not yet been told about stays until it
        // has (`let_go`).
        if self.obj(id)?.held != 0 {
            return Ok(());
        }
        self.release(id)
    }

    /// Start a revoke on `node`: from now on nothing can be derived from
    /// its object or from anything made from that object's memory.
    pub(crate) fn begin_revoke(&mut self, node: SlotRef) -> Result<(), Error> {
        let mark = self.stamp()?;
        let s = self.slot_mut(node)?;
        let cap = s.cap.ok_or(Error::Internal)?;
        if s.revoking || s.zombie {
            return Err(Error::Internal);
        }
        s.revoking = true;
        s.mark = mark;
        let home = self.revoke_home(cap.obj)?;
        let o = self.obj_mut(home)?;
        o.revokes = o.revokes.checked_add(1).ok_or(Error::Internal)?;
        Ok(())
    }

    /// The object on which a revoke through a capability to `id` is
    /// counted: the object itself, except for a frame of device memory.
    /// Such a frame has no header (the kernel keeps nothing in a device's
    /// memory and nothing of its own beside it), so its revokes are
    /// counted on the device untyped object it was made from, and stop
    /// derivation from all of that object's frames while they run.
    pub(crate) fn revoke_home(&self, id: ObjId) -> Result<ObjId, Error> {
        let o = self.obj(id)?;
        if o.device && o.kind == Some(Kind::Frame) {
            return o.parent.ok_or(Error::Internal);
        }
        Ok(id)
    }

    /// Empty a slot that has no children and is not a zombie. If it held
    /// the last capability to its object, the object goes: at once, or, for
    /// a CNode, by turning the slot into a zombie.
    pub(crate) fn clear_leaf(&mut self, node: SlotRef) -> Result<(), Error> {
        let s = *self.slot(node)?;
        let cap = s.cap.ok_or(Error::Internal)?;
        if s.first_child.is_some() || s.zombie {
            return Err(Error::Internal);
        }
        let o = *self.obj(cap.obj)?;
        let waited_at = o.kind == Some(Kind::Endpoint) && self.any_waiter(cap.obj)?.is_some();
        let stays = o.kind == Some(Kind::Thread) && self.thread_stays(cap.obj)?;
        if o.caps == 1 && (o.kind == Some(Kind::CNode) || waited_at || stays) {
            // Stay in the slot and in the tree until the CNode is emptied,
            // every thread waiting at the endpoint has been woken, or
            // the thread's own slots have been dealt with.
            self.end_revoke(node)?;
            self.slot_mut(node)?.zombie = true;
            let o = self.obj_mut(cap.obj)?;
            o.dying = true;
            o.zombie_slot = Some(node);
            // A thread stops being one at once: only the slots that
            // take steps are left to empty.
            if stays {
                self.detach_thread(cap.obj)?;
            }
            // And if this was a thread's root CNode, the thread has none.
            self.bereave(node)?;
            return Ok(());
        }
        self.vacate(node)?;
        let o = self.obj_mut(cap.obj)?;
        o.caps = o.caps.checked_sub(1).ok_or(Error::Internal)?;
        let o = *o;
        // The last capability to a page table, an address space or a DMA
        // domain is gone: the table comes out as it is, at once, whether
        // or not the object itself must wait for an invalidation.
        if o.caps == 0 {
            self.detach(cap.obj)?;
        }
        // An untyped object with live objects in it stays until they go,
        // and a frame some core may still reach until it has been told.
        if o.caps == 0 && o.children == 0 && o.held == 0 {
            self.release(cap.obj)?;
        }
        Ok(())
    }

    /// An invalidation record now names the frame, the page table, or
    /// the address space or DMA domain (whose root table is part of the
    /// object): keep the object, and its memory, until the record is
    /// retired.
    pub(crate) fn hold(&mut self, frame: ObjId) -> Result<(), Error> {
        let o = self.obj_mut(frame)?;
        if !matches!(
            o.kind,
            Some(
                Kind::Frame
                    | Kind::PageTable
                    | Kind::AddressSpace
                    | Kind::DmaDomain
                    | Kind::Thread
                    | Kind::IrqHandler
            )
        ) {
            return Err(Error::Internal);
        }
        o.held = o.held.checked_add(1).ok_or(Error::Internal)?;
        Ok(())
    }

    /// A record that named the object has been retired. If it was the
    /// last and no capability names the object, the object goes now;
    /// unless it is still part of a destruction made in steps (a thread
    /// with a root CNode to let go of): then it goes when its turn in
    /// that destruction comes (`release_member`).
    pub(crate) fn let_go(&mut self, frame: ObjId) -> Result<(), Error> {
        let o = self.obj_mut(frame)?;
        o.held = o.held.checked_sub(1).ok_or(Error::Internal)?;
        if o.held == 0 && o.caps == 0 && !o.dying {
            self.release(frame)?;
        }
        Ok(())
    }

    /// Fold the destruction rooted at the zombie in `slot` into the one
    /// rooted at `root`: the slot is emptied and the other root, with its
    /// members, joins `root`'s list.
    fn adopt(&mut self, root: ObjId, slot: SlotRef) -> Result<(), Error> {
        let cap = self.vacate(slot)?;
        let other = cap.obj;
        let o = *self.obj(other)?;
        if other == root || !o.dying || o.zombie_slot != Some(slot) {
            return Err(Error::Internal);
        }
        // The other root's husk held only the slot just emptied. If it is
        // already off the list it can go; otherwise it is still a member
        // and is released when its turn comes.
        if let Some(h) = o.husk {
            if self.obj(h)?.parked {
                self.release_member(h)?;
            }
        }
        let old_head = self.obj(root)?.head;
        if let Some(last) = o.tail {
            self.obj_mut(last)?.next = old_head;
        }
        {
            let m = self.obj_mut(other)?;
            m.caps = 0;
            m.zombie_slot = None;
            m.next = if o.tail.is_some() { o.head } else { old_head };
            m.head = None;
            m.tail = None;
            m.husk = None;
        }
        let r = self.obj_mut(root)?;
        r.head = Some(other);
        if r.tail.is_none() {
            r.tail = Some(o.tail.unwrap_or(other));
        }
        Ok(())
    }

    /// Whether the untyped object `id` is the memory `memory` or was
    /// made from it, however many steps down. With no memory named (a
    /// destruction rooted in an object made at boot) everything is.
    fn within(&self, id: ObjId, memory: Option<ObjId>) -> Result<bool, Error> {
        let Some(memory) = memory else {
            return Ok(true);
        };
        let mut at = Some(id);
        for _ in 0..=usize::from(MAX_UNTYPED_BITS) {
            match at {
                Some(a) if a == memory => return Ok(true),
                Some(a) => at = self.obj(a)?.parent,
                None => return Ok(false),
            }
        }
        Err(Error::Internal)
    }

    /// Move the zombie in `slot` to the park slot of its own object. Its
    /// place in the derivation tree stays, so a revoke above still
    /// finds it and finishes the destruction; nothing else can.
    fn park(&mut self, slot: SlotRef) -> Result<(), Error> {
        let s = *self.slot(slot)?;
        let cap = s.cap.ok_or(Error::Internal)?;
        let to = SlotRef {
            cnode: cap.obj,
            index: PARK,
        };
        let o = *self.obj(cap.obj)?;
        if !s.zombie
            || s.first_child.is_some()
            || s.revoking
            || s.mapping.is_some()
            || s.runs.is_some()
            || !o.dying
            || o.zombie_slot != Some(slot)
            || o.husk.is_some()
            || self.slot(to)?.cap.is_some()
        {
            return Err(Error::Internal);
        }
        if let Some(p) = s.prev {
            let p = self.slot_mut(p)?;
            if s.prev_is_parent {
                p.first_child = Some(to);
            } else {
                p.next = Some(to);
            }
        }
        if let Some(n) = s.next {
            let n = self.slot_mut(n)?;
            if s.next_is_parent {
                n.last_child = Some(to);
            } else {
                n.prev = Some(to);
            }
        }
        *self.slot_mut(to)? = s;
        *self.slot_mut(slot)? = Slot::EMPTY;
        self.obj_mut(cap.obj)?.zombie_slot = Some(to);
        Ok(())
    }

    /// One step of the destruction rooted at `root`. Returns whether the
    /// destruction is finished, in which case the root's slot is empty.
    fn destroy_step(&mut self, root: ObjId) -> Result<bool, Error> {
        let r = *self.obj(root)?;
        let root_slot = r.zombie_slot.ok_or(Error::Internal)?;
        if !r.dying {
            return Err(Error::Internal);
        }
        // Members first, the root itself last.
        let cur = r.head.unwrap_or(root);
        let c = *self.obj(cur)?;
        // An endpoint has no slots to empty: it has threads to wake, one
        // a step.
        let is_endpoint = c.kind == Some(Kind::Endpoint);
        if is_endpoint {
            if let Some(thread) = self.any_waiter(cur)? {
                self.cancel_wait(thread, Error::PeerGone)?;
                return Ok(false);
            }
        }
        // A thread has a few slots of its own; a CNode has them all.
        let limit = if c.kind == Some(Kind::Thread) {
            usize::from(THREAD_SLOTS)
        } else {
            CN
        };
        // A thread's slots are looked at in the step that finds them
        // empty: a thread with nothing left in it goes in one step, as
        // one that was never a zombie does. (Otherwise a delete of the
        // thread that someone else began and left would cost a revoke
        // from above more than the thread did before.)
        let mut c = c;
        if c.kind == Some(Kind::Thread) {
            for _ in 0..THREAD_SLOTS {
                let at = SlotRef {
                    cnode: cur,
                    index: c.scan,
                };
                if usize::from(c.scan) >= limit || self.slot(at)?.cap.is_some() {
                    break;
                }
                c.scan = c.scan.checked_add(1).ok_or(Error::Internal)?;
            }
            self.obj_mut(cur)?.scan = c.scan;
        }
        if !is_endpoint && usize::from(c.scan) < limit {
            let slot = SlotRef {
                cnode: cur,
                index: c.scan,
            };
            let s = *self.slot(slot)?;
            match s.cap {
                None => self.obj_mut(cur)?.scan = c.scan.checked_add(1).ok_or(Error::Internal)?,
                Some(_) if slot == root_slot => {
                    // The root's own zombie has to stay until the very end.
                    // If it sits in a member, that member is kept as a husk.
                    if cur != root {
                        self.obj_mut(root)?.husk = Some(cur);
                    }
                    self.obj_mut(cur)?.scan = c.scan.checked_add(1).ok_or(Error::Internal)?;
                }
                // A destruction finishes only what was made from the
                // same memory as its root. Another object's unfinished
                // destruction is set aside in that object's own park
                // slot, for whoever takes its memory back.
                Some(cap) if s.zombie => {
                    if self.obj(cap.obj)?.parent == r.parent {
                        self.adopt(root, slot)?;
                    } else {
                        self.park(slot)?;
                    }
                }
                // And it takes back what was made through an untyped
                // capability only for memory within its root's. For
                // other memory the capability is dropped like a copy:
                // what was made through it passes to the capability it
                // came from, where a revoke of that memory finds it.
                Some(cap)
                    if cap.kind == Kind::Untyped
                        && s.first_child.is_some()
                        && !self.within(cap.obj, r.parent)? =>
                {
                    // Never the capability the kernel made at boot,
                    // which has nothing above it to hand them to
                    // (`move_cap` keeps it out of such a CNode).
                    if s.prev.is_none() {
                        return Err(Error::Internal);
                    }
                    self.obj_mut(cap.obj)?.adrift = true;
                    self.hoist_children(slot)?;
                    self.clear_leaf(slot)?;
                }
                Some(_) => self.slot_step(slot, Some(root))?,
            }
            return Ok(false);
        }
        if cur != root {
            // A member is empty: take it off the list and release it.
            let rm = self.obj_mut(root)?;
            rm.head = c.next;
            if c.next.is_none() {
                rm.tail = None;
            }
            self.obj_mut(cur)?.next = None;
            if r.husk == Some(cur) {
                self.obj_mut(cur)?.parked = true;
            } else {
                self.release_member(cur)?;
            }
            return Ok(false);
        }
        // Everything is empty: drop the zombie, the husk and the root.
        self.vacate(root_slot)?;
        if let Some(h) = r.husk {
            self.release_member(h)?;
        }
        *self.obj_mut(root)? = Obj {
            caps: 0,
            ..Self::settled(self.obj(root)?)
        };
        self.release_member(root)?;
        Ok(true)
    }

    /// One step of deleting the descendants of `node`, which must have a
    /// child: remove one descendant that has no children of its own.
    ///
    /// Leaves go first, so a capability is never removed before what was
    /// derived from it, and nothing ever changes place: whatever is left if
    /// the revoke stops early still hangs exactly where it did. The leaf is
    /// found by walking down first children, at most [`MAX_DEPTH`] links.
    /// `chain` is the destruction this step is part of, if any.
    fn revoke_step(&mut self, node: SlotRef, chain: Option<ObjId>) -> Result<(), Error> {
        let mut child = self.slot(node)?.first_child.ok_or(Error::Internal)?;
        let mut links = 0u16;
        while let Some(deeper) = self.slot(child)?.first_child {
            links = links.checked_add(1).ok_or(Error::Internal)?;
            if links > MAX_DEPTH {
                return Err(Error::Internal);
            }
            child = deeper;
        }
        let c = *self.slot(child)?;
        if !c.zombie {
            return self.clear_leaf(child);
        }
        // The child is the root of a destruction.
        let other = c.cap.ok_or(Error::Internal)?.obj;
        match chain {
            // Ours: it must stay to the end, but `node` has to go. It moves
            // out beside `node`, so that it stays below everything above
            // `node` and a revoke there can still find and finish this
            // destruction.
            Some(root) if root == other => {
                self.unlink(child)?;
                self.link_after(node, child)
            }
            // Someone else's, met while destroying: make it part of ours.
            Some(root) => self.adopt(root, child),
            // Met by a revoke: the revoker finishes it.
            None => self.destroy_step(other).map(|_| ()),
        }
    }

    /// One step towards emptying an occupied slot that is not a zombie.
    ///
    /// Copies of the capability go to its parent; a revoke in progress on
    /// it is simply over. An untyped capability that could make objects
    /// (it has the owner's right) is different: what is beneath it is
    /// deleted, because objects made through it must never outlive it under
    /// some other capability, where a revoke of their own untyped would
    /// miss them. While that runs, the slot is marked as for a revoke.
    fn slot_step(&mut self, node: SlotRef, chain: Option<ObjId>) -> Result<(), Error> {
        let s = *self.slot(node)?;
        let cap = s.cap.ok_or(Error::Internal)?;
        if s.zombie {
            return Err(Error::Internal);
        }
        if s.first_child.is_none() {
            self.clear_leaf(node)
        } else if cap.kind == Kind::Untyped && cap.rights.contains(Rights::REVOKE) {
            if !s.revoking {
                self.begin_revoke(node)?;
            }
            self.revoke_step(node, chain)
        } else {
            // Both in one step, so that no capability is ever seen beside
            // one it was copied from while that one still exists. Clearing
            // the slot ends any revoke on it.
            self.hoist_children(node)?;
            self.clear_leaf(node)
        }
    }

    /// Empty one slot, one step per unit of budget, finishing the
    /// destruction of its CNode if it held the last capability to one.
    pub(crate) fn remove_slot(&mut self, node: SlotRef, budget: &mut Budget) -> Result<(), Halt> {
        loop {
            let s = *self.slot(node)?;
            let Some(cap) = s.cap else {
                return Ok(());
            };
            budget.tick()?;
            if s.zombie {
                self.destroy_step(cap.obj)?;
            } else {
                self.slot_step(node, None)?;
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
            let s = *self.slot(node)?;
            if s.cap.is_none() || s.zombie || s.first_child.is_none() {
                return Ok(());
            }
            // Pay for a step before the mark goes up: stopping everyone
            // else's derivation is never free.
            budget.tick()?;
            if !s.revoking {
                self.begin_revoke(node)?;
            }
            self.revoke_step(node, None)?;
        }
    }

    /// Finish every destruction in progress, wherever it is. Not a kernel
    /// operation: it stands for the holders of the zombies, or of anything
    /// above them, coming back to finish. Tests use it to reach a state with
    /// nothing pending.
    pub(crate) fn finish_all(&mut self, budget: &mut Budget) -> Result<(), Halt> {
        loop {
            let root = self
                .objs
                .iter()
                .position(|o| o.dying && o.zombie_slot.is_some());
            let Some(root) = root else {
                return Ok(());
            };
            let root = ObjId(u16::try_from(root).map_err(|_| Error::Internal)?);
            budget.tick()?;
            self.destroy_step(root)?;
        }
    }
}
