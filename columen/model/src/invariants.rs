//! The invariants of the capability space, as an executable check.
//!
//! [`State::check`] holds after every step of every operation, including
//! when an operation was preempted. Tests run it after each call; checking
//! builds of the kernel will run the same predicates on the real state.

use crate::state::{Cap, Kind, Obj, ObjId, Slot, SlotRef, State};

/// The first invariant found broken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Violation {
    /// An empty slot has links or a revoke mark.
    EmptySlotNotClean(SlotRef),
    /// A slot outside a live CNode holds a capability.
    CapOutsideCNode(SlotRef),
    /// A link names a slot that does not exist or is empty.
    DanglingLink(SlotRef),
    /// Two linked slots disagree about the link between them.
    LinkMismatch(SlotRef),
    /// The parent chain of a slot does not end.
    Cycle(SlotRef),
    /// A capability names a free object or one of another kind.
    BadCap(SlotRef),
    /// A capability is neither a narrowed copy of its parent nor made from
    /// its parent's memory.
    BadDerivation(SlotRef),
    /// An object's capability count differs from the slots that name it.
    CapCount(ObjId),
    /// A live object has no capability and is neither queued for
    /// destruction nor an untyped object kept alive by its children.
    Unreachable(ObjId),
    /// The destruction queue and the objects' `dying` marks disagree.
    DyingQueue(ObjId),
    /// A free table entry is not in its reset state.
    FreeNotClean(ObjId),
    /// An object's parent is not a live untyped object.
    BadParent(ObjId),
    /// An untyped object's child count or watermark is wrong.
    UntypedAccounting(ObjId),
    /// An object lies outside the handed-out part of its parent.
    OutOfBounds(ObjId),
    /// Two objects made from the same untyped object overlap.
    Overlap(ObjId, ObjId),
    /// A CNode's destruction cursor is wrong.
    Scan(ObjId),
}

type Check = Result<(), Violation>;

fn obj_id(index: usize) -> ObjId {
    // Table sizes are checked at boot to fit in u16.
    ObjId(u16::try_from(index).unwrap_or(u16::MAX))
}

fn size_of(o: &Obj) -> Option<u64> {
    1u64.checked_shl(u32::from(o.bits))
}

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    fn slot_at(&self, r: SlotRef) -> Option<&Slot> {
        self.slots
            .get(usize::from(r.cnode.0))
            .and_then(|row| row.get(usize::from(r.index)))
    }

    fn cap_at(&self, r: SlotRef) -> Option<Cap> {
        self.slot_at(r).and_then(|s| s.cap)
    }

    fn slot_refs(&self) -> impl Iterator<Item = (SlotRef, &Slot)> {
        self.slots.iter().enumerate().flat_map(|(o, row)| {
            row.iter().enumerate().map(move |(i, s)| {
                let index = u16::try_from(i).unwrap_or(u16::MAX);
                (
                    SlotRef {
                        cnode: obj_id(o),
                        index,
                    },
                    s,
                )
            })
        })
    }

    /// The parent of a slot in the derivation tree: walk back along the
    /// sibling list to the link marked as a parent link.
    ///
    /// # Errors
    /// `Cycle` if the walk does not end, `DanglingLink` if it leaves the table.
    pub fn parent_of(&self, slot: SlotRef) -> Result<Option<SlotRef>, Violation> {
        let mut at = slot;
        // More steps than there are slots means the list loops.
        for _ in 0..=OBJS.saturating_mul(CN) {
            let s = self.slot_at(at).ok_or(Violation::DanglingLink(slot))?;
            match s.prev {
                None => return Ok(None),
                Some(p) if s.prev_is_parent => return Ok(Some(p)),
                Some(p) => at = p,
            }
        }
        Err(Violation::Cycle(slot))
    }

    /// Whether `ancestor` is a strict ancestor of `slot` in the tree.
    ///
    /// # Errors
    /// As [`State::parent_of`].
    pub fn is_descendant(&self, slot: SlotRef, ancestor: SlotRef) -> Result<bool, Violation> {
        let mut at = slot;
        for _ in 0..=OBJS.saturating_mul(CN) {
            match self.parent_of(at)? {
                None => return Ok(false),
                Some(p) if p == ancestor => return Ok(true),
                Some(p) => at = p,
            }
        }
        Err(Violation::Cycle(slot))
    }

    /// Whether `inner` is `outer` or was made, directly or through nested
    /// untyped objects, from `outer`'s memory.
    fn made_from(&self, inner: ObjId, outer: ObjId) -> bool {
        let mut at = inner;
        for _ in 0..=OBJS {
            if at == outer {
                return true;
            }
            match self.objs.get(usize::from(at.0)).and_then(|o| o.parent) {
                Some(p) => at = p,
                None => return false,
            }
        }
        false
    }

    /// Check every invariant.
    ///
    /// # Errors
    /// The first [`Violation`] found.
    pub fn check(&self) -> Check {
        self.check_slots()?;
        self.check_objects()?;
        self.check_untyped()?;
        self.check_dying()
    }

    fn check_slots(&self) -> Check {
        for (r, s) in self.slot_refs() {
            let Some(cap) = s.cap else {
                if *s != Slot::EMPTY {
                    return Err(Violation::EmptySlotNotClean(r));
                }
                continue;
            };
            let holder = self.objs.get(usize::from(r.cnode.0));
            if holder.and_then(|o| o.kind) != Some(Kind::CNode) {
                return Err(Violation::CapOutsideCNode(r));
            }
            let target = self.objs.get(usize::from(cap.obj.0));
            if target.and_then(|o| o.kind) != Some(cap.kind) {
                return Err(Violation::BadCap(r));
            }
            if !cap.kind.badgeable() && cap.badge != 0 {
                return Err(Violation::BadCap(r));
            }
            if s.prev.is_none() && s.prev_is_parent {
                return Err(Violation::LinkMismatch(r));
            }

            // Each link must be answered by the slot it names.
            if let Some(n) = s.next {
                let ns = self.slot_at(n).ok_or(Violation::DanglingLink(r))?;
                if ns.cap.is_none() {
                    return Err(Violation::DanglingLink(r));
                }
                if ns.prev != Some(r) || ns.prev_is_parent {
                    return Err(Violation::LinkMismatch(r));
                }
            }
            if let Some(c) = s.first_child {
                let cs = self.slot_at(c).ok_or(Violation::DanglingLink(r))?;
                if cs.cap.is_none() {
                    return Err(Violation::DanglingLink(r));
                }
                if cs.prev != Some(r) || !cs.prev_is_parent {
                    return Err(Violation::LinkMismatch(r));
                }
            }
            if let Some(p) = s.prev {
                let ps = self.slot_at(p).ok_or(Violation::DanglingLink(r))?;
                if ps.cap.is_none() {
                    return Err(Violation::DanglingLink(r));
                }
                let answered = if s.prev_is_parent {
                    ps.first_child == Some(r)
                } else {
                    ps.next == Some(r)
                };
                if !answered {
                    return Err(Violation::LinkMismatch(r));
                }
            }

            // A child is a narrowed copy of its parent, or an object made
            // from the untyped memory its parent names.
            if let Some(p) = self.parent_of(r)? {
                let pc = self.cap_at(p).ok_or(Violation::DanglingLink(r))?;
                let narrowed = cap.obj == pc.obj
                    && cap.rights.subset_of(pc.rights)
                    && (pc.badge == 0 || pc.badge == cap.badge);
                let carved = cap.obj != pc.obj
                    && pc.kind == Kind::Untyped
                    && self.made_from(cap.obj, pc.obj);
                if !narrowed && !carved {
                    return Err(Violation::BadDerivation(r));
                }
            }
            // The whole chain of ancestors must end.
            self.is_descendant(r, r).and_then(|looped| {
                if looped {
                    Err(Violation::Cycle(r))
                } else {
                    Ok(())
                }
            })?;
        }
        Ok(())
    }

    fn check_objects(&self) -> Check {
        for (i, o) in self.objs.iter().enumerate() {
            let id = obj_id(i);
            let named = self
                .slot_refs()
                .filter(|(_, s)| s.cap.is_some_and(|c| c.obj == id))
                .count();
            if u32::try_from(named).ok() != Some(o.caps) {
                return Err(Violation::CapCount(id));
            }
            let Some(kind) = o.kind else {
                if *o != Obj::FREE {
                    return Err(Violation::FreeNotClean(id));
                }
                continue;
            };
            if o.caps == 0 && !o.dying && !(kind == Kind::Untyped && o.children > 0) {
                return Err(Violation::Unreachable(id));
            }
            if o.dying && o.caps != 0 {
                return Err(Violation::DyingQueue(id));
            }
            if kind != Kind::Untyped && (o.children != 0 || o.watermark != 0) {
                return Err(Violation::UntypedAccounting(id));
            }
            if let Some(p) = o.parent {
                let parent = self
                    .objs
                    .get(usize::from(p.0))
                    .ok_or(Violation::BadParent(id))?;
                if parent.kind != Some(Kind::Untyped) || p == id {
                    return Err(Violation::BadParent(id));
                }
            }
            // While a CNode is destroyed, slots behind the cursor are empty.
            if kind == Kind::CNode {
                if usize::from(o.scan) > CN || (!o.dying && o.scan != 0) {
                    return Err(Violation::Scan(id));
                }
                let row = self.slots.get(i).ok_or(Violation::Scan(id))?;
                if row
                    .iter()
                    .take(usize::from(o.scan))
                    .any(|s| s.cap.is_some())
                {
                    return Err(Violation::Scan(id));
                }
            } else if o.scan != 0 {
                return Err(Violation::Scan(id));
            }
        }
        Ok(())
    }

    fn check_untyped(&self) -> Check {
        for (i, u) in self.objs.iter().enumerate() {
            if u.kind != Some(Kind::Untyped) {
                continue;
            }
            let id = obj_id(i);
            let size = size_of(u).ok_or(Violation::UntypedAccounting(id))?;
            let made = self
                .objs
                .iter()
                .filter(|c| c.kind.is_some() && c.parent == Some(id))
                .count();
            if u32::try_from(made).ok() != Some(u.children)
                || u.watermark > size
                || (u.children == 0 && u.watermark != 0)
            {
                return Err(Violation::UntypedAccounting(id));
            }
            let used_end = u
                .base
                .checked_add(u.watermark)
                .ok_or(Violation::UntypedAccounting(id))?;
            for (j, c) in self.objs.iter().enumerate() {
                if c.kind.is_none() || c.parent != Some(id) {
                    continue;
                }
                let cid = obj_id(j);
                let csize = size_of(c).ok_or(Violation::OutOfBounds(cid))?;
                let cend = c
                    .base
                    .checked_add(csize)
                    .ok_or(Violation::OutOfBounds(cid))?;
                let aligned = csize.checked_sub(1).is_some_and(|m| c.base & m == 0);
                if c.base < u.base || cend > used_end || !aligned || c.bits > u.bits {
                    return Err(Violation::OutOfBounds(cid));
                }
                for (k, d) in self.objs.iter().enumerate().skip(j.saturating_add(1)) {
                    if d.kind.is_none() || d.parent != Some(id) {
                        continue;
                    }
                    let dend = size_of(d).and_then(|s| d.base.checked_add(s));
                    let apart = dend.is_some_and(|dend| cend <= d.base || dend <= c.base);
                    if !apart {
                        return Err(Violation::Overlap(cid, obj_id(k)));
                    }
                }
            }
        }
        Ok(())
    }

    fn check_dying(&self) -> Check {
        let queue = self
            .dying
            .get(..self.dying_len)
            .ok_or(Violation::DyingQueue(ObjId(0)))?;
        for (n, id) in queue.iter().enumerate() {
            let o = self
                .objs
                .get(usize::from(id.0))
                .ok_or(Violation::DyingQueue(*id))?;
            if o.kind.is_none() || !o.dying || queue.iter().take(n).any(|e| e == id) {
                return Err(Violation::DyingQueue(*id));
            }
        }
        for (i, o) in self.objs.iter().enumerate() {
            let id = obj_id(i);
            if o.dying && !queue.contains(&id) {
                return Err(Violation::DyingQueue(id));
            }
        }
        Ok(())
    }
}

/// The check is only worth something if it fails on a broken state. Each
/// test here breaks one thing by hand and expects the matching violation.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::Violation;
    use crate::state::{Kind, ObjId, Progress, Rights, SlotRef, State};

    type S = State<8, 6>;
    const BIG: u32 = 1_000_000;

    fn root(index: u16) -> SlotRef {
        SlotRef {
            cnode: S::ROOT_CNODE,
            index,
        }
    }

    /// Root CNode, boot untyped, an endpoint in slot 2 with a copy in slot 3,
    /// and a frame in slot 4.
    fn sample() -> S {
        let mut s = S::boot(16).unwrap();
        let u = S::BOOT_UNTYPED_SLOT;
        assert_eq!(
            s.retype(u, Kind::Endpoint, 0, &[root(2)], BIG),
            Ok(Progress::Done)
        );
        assert_eq!(
            s.copy(root(2), root(3), Rights::READ, BIG),
            Ok(Progress::Done)
        );
        assert_eq!(
            s.retype(u, Kind::Frame, 0, &[root(4)], BIG),
            Ok(Progress::Done)
        );
        s.check().unwrap();
        s
    }

    #[test]
    fn a_wrong_capability_count_is_caught() {
        let mut s = sample();
        s.objs[2].caps += 1;
        assert_eq!(s.check(), Err(Violation::CapCount(ObjId(2))));
    }

    #[test]
    fn a_capability_to_a_free_object_is_caught() {
        let mut s = sample();
        s.slots[0][4].cap.as_mut().unwrap().obj = ObjId(7);
        assert_eq!(s.check(), Err(Violation::BadCap(root(4))));
    }

    #[test]
    fn a_copy_with_more_rights_than_its_parent_is_caught() {
        let mut s = sample();
        s.slots[0][2].cap.as_mut().unwrap().rights = Rights::NONE;
        assert_eq!(s.check(), Err(Violation::BadDerivation(root(3))));
    }

    #[test]
    fn a_changed_badge_is_caught() {
        let mut s = sample();
        s.slots[0][2].cap.as_mut().unwrap().badge = 5;
        s.slots[0][3].cap.as_mut().unwrap().badge = 6;
        assert_eq!(s.check(), Err(Violation::BadDerivation(root(3))));
    }

    #[test]
    fn a_one_sided_link_is_caught() {
        let mut s = sample();
        s.slots[0][2].first_child = None;
        assert_eq!(s.check(), Err(Violation::LinkMismatch(root(3))));
    }

    #[test]
    fn a_sibling_loop_is_caught() {
        let mut s = sample();
        // Slots 4 and 2 are siblings under the untyped; tie them in a ring.
        s.slots[0][1].first_child = None;
        s.slots[0][4].prev = Some(root(2));
        s.slots[0][4].prev_is_parent = false;
        s.slots[0][2].next = Some(root(4));
        s.slots[0][2].prev = Some(root(4));
        s.slots[0][4].next = Some(root(2));
        assert!(
            matches!(s.check(), Err(Violation::Cycle(_))),
            "{:?}",
            s.check()
        );
    }

    #[test]
    fn links_on_an_empty_slot_are_caught() {
        let mut s = sample();
        s.slots[0][5].revoking = true;
        assert_eq!(s.check(), Err(Violation::EmptySlotNotClean(root(5))));
    }

    #[test]
    fn a_capability_outside_a_cnode_is_caught() {
        let mut s = sample();
        s.slots[2][0] = s.slots[0][4];
        assert_eq!(
            s.check(),
            Err(Violation::CapOutsideCNode(SlotRef {
                cnode: ObjId(2),
                index: 0
            }))
        );
    }

    #[test]
    fn an_unreachable_object_is_caught() {
        let mut s = sample();
        s.slots[0][4] = crate::state::Slot::EMPTY;
        s.slots[0][2].prev = Some(S::BOOT_UNTYPED_SLOT);
        s.slots[0][2].prev_is_parent = true;
        s.slots[0][1].first_child = Some(root(2));
        s.objs[3].caps = 0;
        assert_eq!(s.check(), Err(Violation::Unreachable(ObjId(3))));
    }

    #[test]
    fn wrong_untyped_accounting_is_caught() {
        let mut s = sample();
        s.objs[1].children += 1;
        assert_eq!(s.check(), Err(Violation::UntypedAccounting(ObjId(1))));
        let mut s = sample();
        s.objs[1].watermark = 1 << 4;
        assert_eq!(s.check(), Err(Violation::OutOfBounds(ObjId(3))));
    }

    #[test]
    fn overlapping_objects_are_caught() {
        let mut s = sample();
        s.objs[3].base = s.objs[2].base;
        s.objs[3].bits = s.objs[2].bits;
        assert_eq!(s.check(), Err(Violation::Overlap(ObjId(2), ObjId(3))));
    }

    #[test]
    fn a_dying_mark_without_a_queue_entry_is_caught() {
        let mut s = sample();
        s.objs[3].dying = true;
        assert_eq!(s.check(), Err(Violation::DyingQueue(ObjId(3))));
    }

    #[test]
    fn a_stale_free_entry_is_caught() {
        let mut s = sample();
        s.objs[7].bits = 4;
        assert_eq!(s.check(), Err(Violation::FreeNotClean(ObjId(7))));
    }
}
