//! The invariants of the capability space, as an executable check.
//!
//! [`State::check`] holds after every step of every operation, including
//! when an operation was preempted. Tests run it after each call; checking
//! builds of the kernel will run the same predicates on the real state.

use crate::ports::{narrower, range};
use crate::state::{
    Access, Kind, Obj, ObjId, Rights, Slot, SlotRef, State, HEADER_BITS, MAX_DEPTH, MAX_FRAME_BITS,
    MAX_TABLE_LEVELS, PARK,
};
use crate::threads::THREAD_SLOTS;
use crate::wait::Wait;

/// The first invariant found broken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Violation {
    /// An empty slot has links, marks or stamps.
    EmptySlotNotClean(SlotRef),
    /// A slot outside a CNode holds a capability.
    CapOutsideCNode(SlotRef),
    /// A link names a slot that does not exist or is empty.
    DanglingLink(SlotRef),
    /// Two linked slots disagree about the link between them.
    LinkMismatch(SlotRef),
    /// The parent chain of a slot does not end.
    Cycle(SlotRef),
    /// A capability names a free object or one of another kind.
    BadCap(SlotRef),
    /// A capability is neither a narrowed copy of its parent nor an object
    /// made from the untyped object its parent names.
    BadDerivation(SlotRef),
    /// A capability to an object made from untyped memory has no parent
    /// in the tree, so no revoke could reach it.
    Orphan(SlotRef),
    /// A capability is not younger than its parent, or a stamp is not in
    /// the past.
    Stamp(SlotRef),
    /// A capability's depth bound is not greater than its parent's, or is
    /// past the limit.
    Depth(SlotRef),
    /// A revoke mark is wrong: on a zombie, without the right to revoke, or
    /// the mark and its stamp disagree.
    RevokeMark(SlotRef),
    /// A capability to an object under revoke, or to something made from
    /// that object's memory, was created after the revoke began.
    DerivedDuringRevoke(SlotRef),
    /// A zombie and the CNode it names disagree, or a zombie has children.
    Zombie(SlotRef),
    /// An object's capability count differs from the slots that name it.
    CapCount(ObjId),
    /// An object's count of revokes in progress differs from the marked
    /// slots that name it.
    RevokeCount(ObjId),
    /// A live object has no capability and is neither part of a destruction
    /// nor an untyped object kept alive by what was made from it.
    Unreachable(ObjId),
    /// The destruction state is inconsistent: a dying object that is not a
    /// CNode, or is not exactly one of root, member or parked husk; a broken
    /// member list; destruction fields on an object that is not dying.
    Destruction(ObjId),
    /// A free table entry is not in its reset state.
    FreeNotClean(ObjId),
    /// An object's parent is not a live untyped object.
    BadParent(ObjId),
    /// An untyped object's child count or watermark is wrong.
    UntypedAccounting(ObjId),
    /// An object lies outside the handed-out part of its parent.
    OutOfBounds(ObjId),
    /// Two objects that should be apart overlap in memory.
    Overlap(ObjId, ObjId),
    /// A CNode's destruction cursor is wrong.
    Scan(ObjId),
    /// Something other than an untyped object or a frame is marked as
    /// device memory, the mark differs from that of the untyped object it
    /// was made from, or a device frame is sealed, run or said to be
    /// zeroed.
    Device(ObjId),
    /// Something that is not an address space has a trap page, or the
    /// frame registered as one still exists and is not a sealed frame
    /// of the smallest size.
    TrapPage(ObjId),
    /// A page table and the space it is installed in do not name each
    /// other, a table's count differs from the mappings recorded as its
    /// entries, or something that is not a table has a count.
    TableAccounting(ObjId),
    /// A thread and its SchedContext do not name each other; a revoke
    /// and the thread it belongs to do not, or that thread cannot run;
    /// or something that is not a thread has a thread's state.
    Thread(ObjId),
    /// A device is attached to what is no live DMA domain, or has no
    /// capability left and is still attached; a domain's count of
    /// devices is not the number attached to it; or something that is
    /// neither has the state of one.
    Attachment(ObjId),
    /// An interrupt handler is bound without its copy of the device's
    /// capability or to another group than that device's, shares an
    /// entry or a vector with another, or counts arrivals it could not
    /// have had.
    Interrupt(ObjId),
    /// A mapping is recorded where none can be: not in a frame capability,
    /// writable without the write right, or executable in a DMA domain.
    BadMapping(SlotRef),
    /// A frame's counters differ from the mappings recorded in the
    /// capabilities that name it, or something that is not a frame has
    /// frame state.
    FrameAccounting(ObjId),
    /// A frame is mapped executable and writable at once.
    WritableAndExecutable(ObjId),
    /// A sealed frame can be written, or was written after it was sealed.
    SealBroken(ObjId),
    /// A frame was written while it was mapped executable.
    ExecutableChanged(ObjId),
    /// A control object that was not made at boot.
    ControlObject(ObjId),
    /// A page the kernel publishes is something other than a frame
    /// of no untyped object that nothing writes, runs or seals.
    Published(ObjId),
    /// A live object that is not untyped memory was not zeroed when it
    /// was made: it may show what the memory held before.
    NotZeroed(ObjId),
    /// A binding on something other than an ExecGrant capability, or a
    /// capability derived from a bound one that is not bound the same way.
    Binding(SlotRef),
    /// An exec ticket for a frame that exists and is not sealed.
    Endorsement(SlotRef),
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
        if r.index == PARK {
            return self.parks.get(usize::from(r.cnode.0));
        }
        self.slots
            .get(usize::from(r.cnode.0))
            .and_then(|row| row.get(usize::from(r.index)))
    }

    pub(crate) fn slot_refs(&self) -> impl Iterator<Item = (SlotRef, &Slot)> {
        let parks = self.parks.iter().enumerate().map(|(o, s)| {
            (
                SlotRef {
                    cnode: obj_id(o),
                    index: PARK,
                },
                s,
            )
        });
        self.slots
            .iter()
            .enumerate()
            .flat_map(|(o, row)| {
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
            .chain(parks)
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

    /// The parent again, found the other way: forward along the sibling
    /// list to the link marked as a parent link.
    fn parent_by_next(&self, slot: SlotRef) -> Result<Option<SlotRef>, Violation> {
        let mut at = slot;
        for _ in 0..=OBJS.saturating_mul(CN) {
            let s = self.slot_at(at).ok_or(Violation::DanglingLink(slot))?;
            match s.next {
                None => return Ok(None),
                Some(p) if s.next_is_parent => return Ok(Some(p)),
                Some(n) => at = n,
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

    /// Whether `outer` is the untyped object `from`, or `from` was made
    /// from it through untyped objects that are all adrift: ones a
    /// destruction from other memory took a capability with children
    /// from.
    fn made_past_adrift(&self, from: Option<ObjId>, outer: ObjId) -> bool {
        let mut at = from;
        for _ in 0..=OBJS {
            if at == Some(outer) {
                return true;
            }
            match at.and_then(|a| self.objs.get(usize::from(a.0))) {
                Some(o) if o.adrift => at = o.parent,
                _ => return false,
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
        self.check_memory()?;
        self.check_destruction()?;
        self.check_revokes()?;
        self.check_frames()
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
            // A thread holds five capabilities of its own, to its
            // address space, to its root CNode, to its message buffer,
            // to its fault endpoint and to its bound notification: plain
            // leaves that a revoke from above reaches. The second and the fourth may be the
            // last to their objects, and so zombies. The third names
            // ordinary memory of one page that nothing seals: the
            // kernel writes it (kernel spec §6.1.3). The fourth is to
            // send with and no more (§4.3a), the fifth to take bits
            // with (§6.3a).
            let own_kind = match r.index {
                0 => cap.kind == Kind::AddressSpace && !s.zombie,
                1 => cap.kind == Kind::CNode,
                2 => {
                    cap.kind == Kind::Frame
                        && !s.zombie
                        && cap.rights == Rights::READ.union(Rights::WRITE)
                        && self.objs.get(usize::from(cap.obj.0)).is_some_and(|f| {
                            !f.device
                                && !f.published
                                && !f.sealed
                                && f.bits == crate::state::FRAME_BITS
                        })
                }
                3 => cap.kind == Kind::Endpoint && cap.rights == Rights::WRITE,
                4 => cap.kind == Kind::Notification && !s.zombie && cap.rights == Rights::READ,
                _ => false,
            };
            let in_thread = holder.and_then(|o| o.kind) == Some(Kind::Thread)
                && own_kind
                && !cap.rights.contains(Rights::REVOKE)
                && s.first_child.is_none()
                && s.mapping.is_none()
                && !s.revoking;
            // An object's park slot holds nothing but the zombie of that
            // object: an unfinished destruction set aside.
            let in_park = r.index == PARK
                && cap.obj == r.cnode
                && s.zombie
                && s.first_child.is_none()
                && s.mapping.is_none()
                && !s.revoking;
            if r.index == PARK && !in_park {
                return Err(Violation::CapOutsideCNode(r));
            }
            // An interrupt handler holds two the same way: to its
            // device and to its notification.
            let handler_kind = match r.index {
                0 => cap.kind == Kind::Device,
                1 => cap.kind == Kind::Notification,
                _ => false,
            };
            let in_handler = holder.and_then(|o| o.kind) == Some(Kind::IrqHandler)
                && handler_kind
                && !cap.rights.contains(Rights::REVOKE)
                && !s.zombie
                && s.first_child.is_none()
                && s.mapping.is_none()
                && !s.revoking;
            if holder.and_then(|o| o.kind) != Some(Kind::CNode)
                && !in_thread
                && !in_handler
                && !in_park
            {
                return Err(Violation::CapOutsideCNode(r));
            }
            let target = self
                .objs
                .get(usize::from(cap.obj.0))
                .ok_or(Violation::BadCap(r))?;
            if target.kind != Some(cap.kind) {
                return Err(Violation::BadCap(r));
            }
            let bad_range = cap.kind == Kind::IoPorts && range(cap.badge).is_none();
            if (!cap.kind.badgeable() && cap.badge != 0) || bad_range {
                return Err(Violation::BadCap(r));
            }
            if (s.prev.is_none() && s.prev_is_parent)
                || (s.next.is_none() && s.next_is_parent)
                || s.first_child.is_some() != s.last_child.is_some()
            {
                return Err(Violation::LinkMismatch(r));
            }
            if s.born >= self.clock || s.mark >= self.clock {
                return Err(Violation::Stamp(r));
            }
            if s.depth > MAX_DEPTH {
                return Err(Violation::Depth(r));
            }
            // A zombie is the one capability of a CNode being destroyed, and
            // a leaf; and such a CNode's capability is a zombie.
            let is_root_cap = target.dying && target.zombie_slot == Some(r);
            if s.zombie != is_root_cap || (s.zombie && s.first_child.is_some()) {
                return Err(Violation::Zombie(r));
            }
            if s.revoking != (s.mark != 0)
                || (s.revoking && (s.zombie || !cap.rights.contains(Rights::REVOKE)))
            {
                return Err(Violation::RevokeMark(r));
            }

            // Each link must be answered by the slot it names.
            if let Some(n) = s.next {
                let ns = self.slot_at(n).ok_or(Violation::DanglingLink(r))?;
                if ns.cap.is_none() {
                    return Err(Violation::DanglingLink(r));
                }
                let answered = if s.next_is_parent {
                    ns.last_child == Some(r)
                } else {
                    ns.prev == Some(r) && !ns.prev_is_parent
                };
                if !answered {
                    return Err(Violation::LinkMismatch(r));
                }
            }
            if let Some(c) = s.last_child {
                let cs = self.slot_at(c).ok_or(Violation::DanglingLink(r))?;
                if cs.cap.is_none() {
                    return Err(Violation::DanglingLink(r));
                }
                if cs.next != Some(r) || !cs.next_is_parent {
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
                    ps.next == Some(r) && !ps.next_is_parent
                };
                if !answered {
                    return Err(Violation::LinkMismatch(r));
                }
            }

            // Whatever was made from untyped memory hangs under some
            // capability, so that a revoke can reach it. (A zombie may be
            // set aside while the capability above it is itself going.)
            if target.parent.is_some() && !s.zombie && self.parent_of(r)?.is_none() {
                return Err(Violation::Orphan(r));
            }
            // Both ends of a sibling list agree about the parent.
            if self.parent_of(r)? != self.parent_by_next(r)? {
                return Err(Violation::LinkMismatch(r));
            }
            if let Some(p) = self.parent_of(r)? {
                let ps = self.slot_at(p).ok_or(Violation::DanglingLink(r))?;
                let pc = ps.cap.ok_or(Violation::DanglingLink(r))?;
                // No authority is created: a child is a narrowed copy of
                // its parent, or an object made from the untyped object its
                // parent names. Made directly from it: an object must sit
                // under a capability to its own untyped, or revoking that
                // untyped would miss it. It sits further up in two cases
                // only: it is a zombie, on its way out; or a destruction
                // from other memory dropped the capability it was made
                // through and handed it to the capability above (spec
                // §3.3), which marks the untyped object adrift.
                let narrowed = cap.obj == pc.obj
                    && cap.rights.subset_of(pc.rights)
                    && match cap.kind {
                        Kind::IoPorts => narrower(pc.badge, cap.badge),
                        _ => pc.badge == 0 || pc.badge == cap.badge,
                    };
                let direct = self.made_past_adrift(target.parent, pc.obj);
                let doomed = s.zombie && self.made_from(cap.obj, pc.obj);
                let carved = cap.obj != pc.obj && pc.kind == Kind::Untyped && (direct || doomed);
                if !narrowed && !carved {
                    return Err(Violation::BadDerivation(r));
                }
                if s.born <= ps.born {
                    return Err(Violation::Stamp(r));
                }
                // The depth bound really bounds: it grows down the tree and
                // never passes the limit, so no walk down is longer.
                if s.depth <= ps.depth {
                    return Err(Violation::Depth(r));
                }
            }
            // The whole chain of ancestors must end.
            if self.is_descendant(r, r)? {
                return Err(Violation::Cycle(r));
            }
        }
        Ok(())
    }

    fn check_objects(&self) -> Check {
        for (i, o) in self.objs.iter().enumerate() {
            let id = obj_id(i);
            let naming = || {
                self.slot_refs()
                    .filter(move |(_, s)| s.cap.is_some_and(|c| c.obj == id))
            };
            if u32::try_from(naming().count()).ok() != Some(o.caps) {
                return Err(Violation::CapCount(id));
            }
            // A revoke is counted on the object its capability names, or,
            // for a frame of device memory, on the device untyped object
            // the frame was made from.
            let marked = self
                .slot_refs()
                .filter(|(_, s)| {
                    s.revoking
                        && s.cap
                            .is_some_and(|c| self.revoke_home(c.obj).ok() == Some(id))
                })
                .count();
            if u32::try_from(marked).ok() != Some(o.revokes) {
                return Err(Violation::RevokeCount(id));
            }
            let Some(kind) = o.kind else {
                if *o != Obj::FREE {
                    return Err(Violation::FreeNotClean(id));
                }
                continue;
            };
            let holdable = matches!(
                kind,
                Kind::Frame
                    | Kind::PageTable
                    | Kind::AddressSpace
                    | Kind::DmaDomain
                    | Kind::Thread
                    | Kind::IrqHandler
            );
            let held = holdable && o.held > 0;
            if o.caps == 0 && !o.dying && !held && !(kind == Kind::Untyped && o.children > 0) {
                return Err(Violation::Unreachable(id));
            }
            if !holdable && o.held != 0 {
                return Err(Violation::Unreachable(id));
            }
            if kind != Kind::Untyped
                && (o.children != 0 || o.watermark != 0 || o.headers != 0 || o.clean != 0)
            {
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
        }
        Ok(())
    }

    /// The headers of what an untyped object made: at least one for each
    /// object still there (a header comes back only with all the rest),
    /// whole headers, below the object's end and above everything handed
    /// out from the front; none in device memory.
    fn headers_fit(&self, u: &Obj, size: u64) -> bool {
        let header = 1u64 << HEADER_BITS;
        let least = u64::from(u.children).checked_mul(header);
        if u.device {
            return u.headers == 0 && u.clean == 0;
        }
        // Clean memory starts at the watermark and stops before the
        // headers (kernel spec §3.4a).
        u.watermark <= u.clean
            && u.clean
                .checked_add(u.headers)
                .is_some_and(|used| used <= size)
            // No further ahead than one call can ask for: the gap
            // before an aligned object and the object (the kernel
            // keeps the difference in 23 bits).
            && u.clean.checked_sub(u.watermark).is_some_and(|ahead| ahead < 2 << MAX_FRAME_BITS)
            && u.headers.checked_rem(header) == Some(0)
            && least.is_some_and(|least| u.headers >= least)
            && u.watermark
                .checked_add(u.headers)
                .is_some_and(|used| used <= size)
            && (u.children != 0 || u.headers == 0)
    }

    /// Objects made from one untyped object lie inside its handed-out part,
    /// aligned and apart; objects made at boot lie apart.
    fn check_memory(&self) -> Check {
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
                || !self.headers_fit(u, size)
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
                // A child untyped is strictly smaller, which is what bounds
                // the walk up the untyped parents in `blocked`.
                let nested_ok = c.kind != Some(Kind::Untyped) || c.bits < u.bits;
                if c.base < u.base || cend > used_end || !aligned || c.bits > u.bits || !nested_ok {
                    return Err(Violation::OutOfBounds(cid));
                }
            }
            self.check_apart(Some(id))?;
        }
        self.check_apart(None)
    }

    /// Objects with the same parent do not overlap.
    fn check_apart(&self, parent: Option<ObjId>) -> Check {
        let group = || {
            self.objs
                .iter()
                .enumerate()
                .filter(move |(_, o)| o.kind.is_some() && o.parent == parent)
        };
        for (j, c) in group() {
            let cid = obj_id(j);
            let cend = size_of(c)
                .and_then(|s| c.base.checked_add(s))
                .ok_or(Violation::OutOfBounds(cid))?;
            for (k, d) in group().filter(|(k, _)| *k > j) {
                let dend = size_of(d).and_then(|s| d.base.checked_add(s));
                if !dend.is_some_and(|dend| cend <= d.base || dend <= c.base) {
                    return Err(Violation::Overlap(cid, obj_id(k)));
                }
            }
        }
        Ok(())
    }

    /// Every dying object is a CNode and exactly one of: the root of a
    /// destruction (its one capability is a zombie), a member on one root's
    /// list, or a root's parked husk.
    fn check_destruction(&self) -> Check {
        // How often each object appears as a member or a parked husk.
        let mut seen = [0u8; OBJS];
        for (i, o) in self.objs.iter().enumerate() {
            let id = obj_id(i);
            let bad = Err(Violation::Destruction(id));
            let is_root = o.dying && o.zombie_slot.is_some();
            // Only a CNode, with slots to empty, and an endpoint, with
            // waiting threads to wake, are destroyed in steps; and an
            // endpoint has no members.
            let is_endpoint = o.kind == Some(Kind::Endpoint);
            let is_thread = o.kind == Some(Kind::Thread);
            if o.dying && o.kind != Some(Kind::CNode) && !is_endpoint && !is_thread {
                return bad;
            }
            if is_endpoint && (o.head.is_some() || o.tail.is_some() || o.husk.is_some()) {
                return bad;
            }
            if !is_root && (o.head.is_some() || o.tail.is_some() || o.husk.is_some()) {
                return bad;
            }
            if !o.dying && (o.zombie_slot.is_some() || o.next.is_some() || o.parked) {
                return bad;
            }
            if o.kind == Some(Kind::CNode) || is_thread {
                self.check_scan(id, o)?;
            } else if o.scan != 0 {
                return Err(Violation::Scan(id));
            }
            if !is_root {
                continue;
            }
            let z = o.zombie_slot.ok_or(Violation::Destruction(id))?;
            let names_it = self
                .slot_at(z)
                .is_some_and(|s| s.zombie && s.cap.is_some_and(|c| c.obj == id));
            if !names_it || o.caps != 1 || o.next.is_some() || o.parked {
                return bad;
            }
            if o.head.is_some() != o.tail.is_some() {
                return bad;
            }
            // Walk the member list.
            let mut at = o.head;
            let mut last = None;
            let mut steps = 0usize;
            while let Some(m) = at {
                let mo = self
                    .objs
                    .get(usize::from(m.0))
                    .ok_or(Violation::Destruction(id))?;
                steps = steps.saturating_add(1);
                if steps > OBJS
                    || !mo.dying
                    || mo.zombie_slot.is_some()
                    || mo.parked
                    || mo.caps != 0
                    || m == id
                {
                    return bad;
                }
                let n = seen
                    .get_mut(usize::from(m.0))
                    .ok_or(Violation::Destruction(id))?;
                *n = n.saturating_add(1);
                last = Some(m);
                at = mo.next;
            }
            if last != o.tail {
                return bad;
            }
            // The husk holds the root's zombie slot; it is on the list
            // until it has been emptied and parked.
            if let Some(h) = o.husk {
                let ho = self
                    .objs
                    .get(usize::from(h.0))
                    .ok_or(Violation::Destruction(id))?;
                if h == id || z.cnode != h || !ho.dying || ho.zombie_slot.is_some() {
                    return bad;
                }
                if ho.parked {
                    if ho.caps != 0
                        || ho.next.is_some()
                        || usize::from(ho.scan) != Self::scanned(ho)
                    {
                        return bad;
                    }
                    let n = seen
                        .get_mut(usize::from(h.0))
                        .ok_or(Violation::Destruction(id))?;
                    *n = n.saturating_add(1);
                }
            }
        }
        for (i, o) in self.objs.iter().enumerate() {
            let expected = u8::from(o.dying && o.zombie_slot.is_none());
            if seen.get(i).copied() != Some(expected) {
                return Err(Violation::Destruction(obj_id(i)));
            }
        }
        Ok(())
    }

    /// How many slots the destruction of the object goes through.
    fn scanned(o: &Obj) -> usize {
        if o.kind == Some(Kind::Thread) {
            usize::from(THREAD_SLOTS)
        } else {
            CN
        }
    }

    /// While a CNode is destroyed, the slots behind its cursor are empty,
    /// except for the zombie of the destruction it is part of, which stays
    /// to the end.
    fn check_scan(&self, id: ObjId, o: &Obj) -> Check {
        if usize::from(o.scan) > Self::scanned(o) || (!o.dying && o.scan != 0) {
            return Err(Violation::Scan(id));
        }
        let row = self
            .slots
            .get(usize::from(id.0))
            .ok_or(Violation::Scan(id))?;
        for s in row.iter().take(usize::from(o.scan)) {
            let Some(cap) = s.cap else { continue };
            let root = self.objs.get(usize::from(cap.obj.0));
            let stays = s.zombie && (cap.obj == id || root.is_some_and(|r| r.husk == Some(id)));
            if !stays {
                return Err(Violation::Scan(id));
            }
        }
        Ok(())
    }

    /// A device is attached to a DMA domain that has a capability, and
    /// each domain counts the devices attached to it.
    fn check_device(&self, id: ObjId, o: &Obj) -> Check {
        let bad = Err(Violation::Attachment(id));
        if o.kind != Some(Kind::Device) && o.attached.is_some() {
            return bad;
        }
        if o.kind != Some(Kind::DmaDomain) && o.devices != 0 {
            return bad;
        }
        if let Some((domain, born)) = o.attached {
            let live = self
                .objs
                .get(usize::from(domain.0))
                .is_some_and(|d| d.kind == Some(Kind::DmaDomain) && d.born == born && d.caps != 0);
            // Neither end outlives its last capability.
            if !live || o.caps == 0 {
                return bad;
            }
        }
        if o.kind == Some(Kind::DmaDomain) {
            let attached = self
                .objs
                .iter()
                .filter(|v| v.kind == Some(Kind::Device) && v.attached == Some((id, o.born)))
                .count();
            if u32::try_from(attached).ok() != Some(o.devices) {
                return bad;
            }
        }
        Ok(())
    }

    /// A bound handler holds its copy of the capability of the
    /// device it is bound to; no two share an entry or a vector of a
    /// core; and only one with a notification has anything pending.
    fn check_handler(&self, id: ObjId, o: &Obj) -> Check {
        let bad = Err(Violation::Interrupt(id));
        if o.kind != Some(Kind::IrqHandler) {
            if o.irq.is_some() || o.pending || o.stormed || o.arrivals != 0 {
                return bad;
            }
            return Ok(());
        }
        let own = |index: usize| {
            self.slots
                .get(usize::from(id.0))
                .and_then(|row| row.get(index))
                .and_then(|slot| slot.cap)
        };
        let device = own(0);
        match (o.irq, device) {
            // Unbound, it may still hold the copy: one that lost its
            // notification does.
            (None, _) => {}
            (Some(irq), Some(cap)) => {
                if self.group_of(cap.obj) != Some(irq.group)
                    || irq.of_refusals() != (irq.vector == crate::irq::NO_VECTOR)
                    || (irq.vector >= self.vectors && !irq.of_refusals())
                    || !irq.count.is_power_of_two()
                    || irq.of_line() && !self.is_line(irq.group, irq.index)
                    || o.caps == 0
                {
                    return bad;
                }
            }
            _ => return bad,
        }
        if (o.irq.is_none() || own(1).is_none()) && (o.pending || o.stormed || o.arrivals != 0) {
            return bad;
        }
        if (o.stormed || o.arrivals != 0) && !o.pending {
            return bad;
        }
        let line = o.irq.is_some_and(|i| i.of_line());
        if line && (o.arrivals != 0 || o.stormed != o.pending)
            || !line && o.stormed != (o.arrivals >= crate::irq::MOST_UNANSWERED)
        {
            return bad;
        }
        if let Some(irq) = o.irq {
            let clash = self.objs.iter().enumerate().any(|(i, other)| {
                i != usize::from(id.0)
                    && other.kind == Some(Kind::IrqHandler)
                    && other.irq.is_some_and(|x| {
                        x.meets(&irq)
                            || (!irq.of_refusals() && x.core == irq.core && x.vector == irq.vector)
                    })
            });
            if clash {
                return bad;
            }
        }
        Ok(())
    }

    /// A lent SchedContext and the Reply objects it is lent through
    /// (kernel spec §6.2): the chain from the SchedContext is as long
    /// as its depth says, every Reply object in it names the
    /// SchedContext and holds a caller that waits for its answer
    /// there, and a Reply object that names a SchedContext is in
    /// that one's chain.
    /// A thread and its reserve name each other; a reserve is bound
    /// to its thread or to nobody, is never lent and has time in it; a
    /// thread that has one is not left with no time and no wait; and a
    /// thread that waits to receive does not hold it (kernel spec
    /// §6.2b).
    fn check_reserve(&self, id: ObjId, o: &Obj) -> Check {
        let bad = Err(Violation::Thread(id));
        let Some((other, born)) = o.reserve else {
            return Ok(());
        };
        let Some(x) = self.objs.get(usize::from(other.0)) else {
            return bad;
        };
        let (thread, t, sched, s) = match (o.kind, x.kind) {
            (Some(Kind::Thread), Some(Kind::SchedContext)) => (id, o, other, x),
            (Some(Kind::SchedContext), Some(Kind::Thread)) => (other, x, id, o),
            _ => return bad,
        };
        if x.born != born || x.reserve != Some((id, o.born)) {
            return bad;
        }
        if s.lent.is_some()
            || s.depth != 0
            || !s.budget
            || s.sched.is_some_and(|(b, _)| b != thread)
        {
            return bad;
        }
        let on = t.sched.is_some_and(|(b, _)| b == sched);
        if t.caps != 0 && !t.dying && t.sched.is_none() && t.wait.is_none() {
            return bad;
        }
        if on && matches!(t.wait, Some(crate::wait::Wait::Receiving { .. })) {
            return bad;
        }
        Ok(())
    }

    /// The two of a pair of SchedContexts name each other; one is the
    /// first and one is current; both have time and are on one core;
    /// neither is a reserve; they have one number; the one that rests is nobody's and on no
    /// timer; somebody has the pair or it was never bound; and whoever
    /// has it is held only while neither has time, until the earlier
    /// of the two is filled (kernel spec §8.4).
    fn check_second(&self, id: ObjId, o: &Obj) -> Check {
        let bad = Err(Violation::Thread(id));
        let Some((other, born)) = o.second else {
            return if o.is_first || o.rests { bad } else { Ok(()) };
        };
        let Some(x) = self.objs.get(usize::from(other.0)) else {
            return bad;
        };
        let pair = o.kind == Some(Kind::SchedContext)
            && x.kind == o.kind
            && x.born == born
            && x.second == Some((id, o.born))
            && x.is_first != o.is_first
            && x.rests != o.rests
            && x.core == o.core
            && x.number == o.number;
        if !pair || !o.budget || o.caps == 0 || o.reserve.is_some() {
            return bad;
        }
        if o.rests && (o.sched.is_some() || o.lent.is_some() || o.depth != 0 || o.until.is_some()) {
            return bad;
        }
        let held = |s: &Obj| s.slice.is_some() && s.left == 0;
        if !o.rests && held(o) && (!held(x) || x.period < o.period) {
            return bad;
        }
        Ok(())
    }

    fn check_lent(&self, id: ObjId, o: &Obj) -> Check {
        let bad = Err(Violation::Thread(id));
        let is_sched = o.kind == Some(Kind::SchedContext);
        let is_reply = o.kind == Some(Kind::Reply);
        if (!is_sched && !is_reply && o.lent.is_some())
            || (!is_reply && o.outer.is_some())
            || (!is_sched && o.depth != 0)
        {
            return bad;
        }
        // A Reply object names the thread that took its caller for
        // exactly as long as it holds a caller (kernel spec §6.2d),
        // and only a frame has a hint word.
        let caller = is_reply
            && o.holds.is_some_and(|(t, _)| {
                let waits = self.objs.get(usize::from(t.0)).and_then(|t| t.wait);
                matches!(waits, Some(Wait::Answering { .. }))
            });
        if o.taker.is_some() != caller || (o.kind != Some(Kind::Frame) && o.hinted != 0) {
            return bad;
        }
        let chain = |sched: ObjId, s: &Obj| -> Option<(usize, bool)> {
            let (mut found, mut has) = (0usize, false);
            let mut at = s.lent;
            while let Some((reply, born)) = at {
                let r = self.objs.get(usize::from(reply.0))?;
                let named = r.kind == Some(Kind::Reply)
                    && r.born == born
                    && r.lent == Some((sched, s.born));
                let (caller, stamp) = r.holds?;
                let c = self.objs.get(usize::from(caller.0))?;
                let waits = c.born == stamp
                    && matches!(c.wait, Some(Wait::Answering { reply: at, .. }) if at == (reply, born));
                if !named || !waits || found >= usize::from(crate::MAX_LEND_DEPTH) {
                    return None;
                }
                found = found.saturating_add(1);
                has |= reply == id;
                at = r.outer;
            }
            Some((found, has))
        };
        if is_sched {
            let Some((found, _)) = chain(id, o) else {
                return bad;
            };
            if found != usize::from(o.depth) || (o.lent.is_some() && o.caps == 0) {
                return bad;
            }
        }
        if let (true, Some((sched, born))) = (is_reply, o.lent) {
            let Some(s) = self.objs.get(usize::from(sched.0)) else {
                return bad;
            };
            let live = s.kind == Some(Kind::SchedContext) && s.born == born;
            if !live || !chain(sched, s).is_some_and(|(_, has)| has) {
                return bad;
            }
        }
        Ok(())
    }

    /// A thread and its SchedContext name each other; a thread's revoke
    /// is a revoke in progress that names the thread, and the thread can
    /// run.
    fn check_thread(&self, id: ObjId, o: &Obj) -> Check {
        let bad = Err(Violation::Thread(id));
        let is_thread = o.kind == Some(Kind::Thread);
        let is_sched = o.kind == Some(Kind::SchedContext);
        if !is_thread && (o.started || o.revoking.is_some()) {
            return bad;
        }
        let ranks = is_thread || is_sched;
        if o.level.max(o.most) > crate::MOST_LEVEL || (!ranks && o.level.max(o.most) != 0) {
            return bad;
        }
        // A thread's most is that of the time it has its level from,
        // and none is left over (review finding C-P-2).
        if is_thread && o.caps != 0 && !o.dying {
            let given = self.ranks_by(id).ok().flatten();
            let given = given.and_then(|s| self.objs.get(usize::from(s.0)));
            if o.most != given.map_or(0, |s| s.most) {
                return bad;
            }
        }
        if (!is_sched && o.budget) || (!is_thread && !is_sched && o.sched.is_some()) {
            return bad;
        }
        if let Some((other, born)) = o.sched {
            let wanted = if is_thread {
                Kind::SchedContext
            } else {
                Kind::Thread
            };
            let paired = self.objs.get(usize::from(other.0)).is_some_and(|x| {
                x.kind == Some(wanted) && x.born == born && x.sched == Some((id, o.born))
            });
            // Neither end outlives its last capability.
            if !paired || o.caps == 0 {
                return bad;
            }
        }
        self.check_lent(id, o)?;
        self.check_reserve(id, o)?;
        self.check_second(id, o)?;
        // A deadline is a waiting thread's, for as long as it waits
        // (kernel spec §8.1), whatever it waits in.
        // And the count at which a SchedContext that is out of time
        // has its budget again is one's whose budget is used up
        // before its period ended (kernel spec §8.2).
        let waits = is_thread && o.wait.is_some();
        let out = is_sched && o.budget && o.slice.is_some() && o.left == 0;
        if o.until.is_some() && !waits && !out {
            return bad;
        }
        if is_sched {
            let whole = o.slice.is_none_or(|(budget, period)| {
                budget <= period && o.left <= budget && o.budget == (budget != 0)
            });
            let filled = o.until.map(|(until, _)| until);
            if !whole || (out && !o.rests && (filled.is_none() || filled != o.period)) {
                return bad;
            }
            if o.slice.is_none() && (o.left != 0 || o.period.is_some()) {
                return bad;
            }
            // Only a budget owes, for what ran past it or for calls cut
            // from it.
            let counted = o.budget && o.slice.is_some();
            if !counted && (o.owes != 0 || o.cut_left != 0) {
                return bad;
            }
        } else if o.slice.is_some()
            || o.left != 0
            || o.owes != 0
            || o.cut_left != 0
            || o.period.is_some()
        {
            return bad;
        }
        // A server goes on for a call that was cut on its reserve, and
        // not while it waits to receive the next.
        let receives = matches!(o.wait, Some(crate::wait::Wait::Receiving { .. }));
        if o.cut_for.is_some() && (!is_thread || o.reserve.is_none() || receives) {
            return bad;
        }
        // A thread being destroyed is one no longer: all that is left of
        // it is the slots of its root CNode and its fault endpoint.
        if is_thread && o.dying {
            let own = |index: u16| self.slot_at(SlotRef { cnode: id, index });
            let gone = [0, 2, 4]
                .iter()
                .any(|i| own(*i).is_some_and(|s| s.cap.is_some()));
            if o.sched.is_some() || o.wait.is_some() || o.revoking.is_some() || gone {
                return bad;
            }
            // And those hold what kept it from going at once: the last
            // capability to the CNode or the endpoint, or its zombie.
            // Nothing is ever put there again.
            for index in [1, 3] {
                let kept = own(index).filter(|s| !s.zombie).and_then(|s| s.cap);
                let last = |cap: crate::Cap| {
                    self.objs
                        .get(usize::from(cap.obj.0))
                        .is_some_and(|c| c.caps == 1)
                };
                if kept.is_some_and(|cap| !last(cap)) {
                    return bad;
                }
            }
        }
        // Waiting: only a started thread with capabilities to it waits,
        // at an endpoint that still exists, and a Reply object and the
        // thread it holds name each other, as do a notification and
        // the one thread waiting at it.
        let holder = matches!(o.kind, Some(Kind::Reply | Kind::Notification));
        let took = o.whom != (0, 0) || o.took != 0;
        if (receives || !is_thread) && took {
            return bad;
        }
        if o.number != 0 && o.kind != Some(Kind::SchedContext) {
            return bad;
        }
        if !is_thread && (o.faults != 0 || o.heard) {
            return bad;
        }
        if (!is_thread && (o.wait.is_some() || o.answer.is_some()))
            || (!holder && o.holds.is_some())
        {
            return bad;
        }
        let exists = |x: (ObjId, u64), kind: Kind| {
            self.objs
                .get(usize::from(x.0 .0))
                .is_some_and(|e| e.kind == Some(kind) && e.born == x.1)
        };
        let held_by = |reply: (ObjId, u64)| {
            exists(reply, Kind::Reply)
                && self
                    .objs
                    .get(usize::from(reply.0 .0))
                    .is_some_and(|r| r.holds == Some((id, o.born)))
        };
        if let Some(wait) = o.wait {
            let sound = match wait {
                // A call names its endpoint's capability by an address,
                // a fault's report goes through the thread's own, which
                // it does not outlive (review finding C-F-5).
                Wait::Calling { ep, via, fault, .. } => {
                    exists(ep, Kind::Endpoint)
                        && via.is_none() == fault
                        && (!fault || self.fault_endpoint(id) == Some(ep.0))
                }
                // A notification it listens to holds it, as one it
                // waits at would.
                Wait::Receiving {
                    ep, reply, also, ..
                } => {
                    exists(ep, Kind::Endpoint)
                        && held_by(reply)
                        && also.is_none_or(|n| {
                            exists(n, Kind::Notification)
                                && self.bound_of(id) == Some(n.0)
                                && self.objs.get(usize::from(n.0 .0)).is_some_and(|n| {
                                    n.holds == Some((id, o.born)) && n.signalled == 0
                                })
                        })
                }
                Wait::Answering { reply, .. } => held_by(reply),
                // The notification holds this thread and has no bits:
                // a thread waits only at an empty word.
                Wait::Notified { notification, .. } => {
                    exists(notification, Kind::Notification)
                        && self
                            .objs
                            .get(usize::from(notification.0 .0))
                            .is_some_and(|n| n.holds == Some((id, o.born)) && n.signalled == 0)
                }
            };
            if !sound || !o.started || o.caps == 0 || o.revoking.is_some() {
                return bad;
            }
            // A thread that waits for its fault to be heard sends and
            // takes no capability, no word beyond the registers, and
            // has no deadline (kernel spec §4.3a).
            let plain = match wait {
                Wait::Calling {
                    fault: true,
                    items,
                    into,
                    long,
                    ..
                } => items.iter().all(Option::is_none) && into.iter().all(Option::is_none) && !long,
                Wait::Answering {
                    fault: true, into, ..
                } => into.iter().all(Option::is_none),
                _ => true,
            };
            let fault = matches!(
                wait,
                Wait::Calling { fault: true, .. } | Wait::Answering { fault: true, .. }
            );
            if !plain || (fault && o.until.is_some()) {
                return bad;
            }
        }
        // Only a notification somebody still names has bits.
        if o.signalled != 0 && (o.kind != Some(Kind::Notification) || o.caps == 0) {
            return bad;
        }
        if let Some((thread, born)) = o.holds {
            let mutual = self.objs.get(usize::from(thread.0)).is_some_and(|t| {
                t.kind == Some(Kind::Thread)
                    && t.born == born
                    && match t.wait {
                        Some(Wait::Receiving { also: Some(n), .. })
                            if o.kind == Some(Kind::Notification) =>
                        {
                            n == (id, o.born)
                        }
                        Some(Wait::Receiving { reply, .. } | Wait::Answering { reply, .. }) => {
                            o.kind == Some(Kind::Reply) && reply == (id, o.born)
                        }
                        Some(Wait::Notified { notification, .. }) => {
                            o.kind == Some(Kind::Notification) && notification == (id, o.born)
                        }
                        _ => false,
                    }
            });
            if !mutual || o.caps == 0 {
                return bad;
            }
        }
        if let Some(slot) = o.revoking {
            let named = self.slot(slot).is_ok_and(|s| {
                s.revoking && s.cap.is_some() && !s.zombie && s.revoker == Some((id, o.born))
            });
            if !named || !self.can_run(id) || self.thread_space(id).is_none() {
                return bad;
            }
        }
        Ok(())
    }

    /// Whether more page tables that exist stand above one another,
    /// from this one up, than there are levels.
    fn too_deep(&self, id: ObjId) -> bool {
        let mut at = self.objs.get(usize::from(id.0));
        let mut levels = 0u8;
        while let Some(o) = at.filter(|o| o.kind == Some(Kind::PageTable)) {
            levels = levels.saturating_add(1);
            if levels > MAX_TABLE_LEVELS {
                return true;
            }
            at = o
                .installed
                .and_then(|(up, born)| self.objs.get(usize::from(up.0)).filter(|p| p.born == born));
        }
        false
    }

    /// A page table and its space name each other, and a table counts
    /// exactly the mappings recorded as its entries.
    fn check_table(&self, id: ObjId, o: &Obj) -> Check {
        let bad = Err(Violation::TableAccounting(id));
        let is_table = o.kind == Some(Kind::PageTable);
        let is_space = matches!(o.kind, Some(Kind::AddressSpace | Kind::DmaDomain));
        if !is_table && (o.installed.is_some() || o.entries != 0 || o.tables != 0) {
            return bad;
        }
        if !is_space && o.table.is_some() {
            return bad;
        }
        let other = |link: Option<(ObjId, u64)>| {
            link.map(|(x, born)| {
                self.objs
                    .get(usize::from(x.0))
                    .filter(|p| p.kind.is_some() && p.born == born)
            })
        };
        // Installed means reachable by a walk: only a table that still
        // has a capability is, and its space names it back.
        match other(o.installed) {
            None => {}
            // A lower table's record of a table above that is gone: it is
            // installed nowhere (`table_place`).
            Some(None) if is_table => {}
            Some(Some(p)) if p.table == Some((id, o.born)) && o.caps != 0 => {}
            // A level down, in another table: with it, no more tables
            // above one another than there are levels.
            Some(Some(p))
                if p.kind == Some(Kind::PageTable) && o.caps != 0 && !self.too_deep(id) => {}
            Some(_) => return bad,
        }
        match other(o.table) {
            None => {}
            Some(Some(p))
                if p.kind == Some(Kind::PageTable) && p.installed == Some((id, o.born)) => {}
            Some(_) => return bad,
        }
        if is_table {
            let n = self
                .slot_refs()
                .filter(|(_, s)| {
                    s.cap.is_some()
                        && s.mapping
                            .is_some_and(|m| m.table == id && m.table_born == o.born)
                })
                .count();
            if u32::try_from(n).ok() != Some(o.entries) {
                return bad;
            }
            let lower = self
                .objs
                .iter()
                .filter(|t| t.kind == Some(Kind::PageTable) && t.installed == Some((id, o.born)))
                .count();
            if u32::try_from(lower).ok() != Some(o.tables) {
                return bad;
            }
        }
        Ok(())
    }

    /// The rules of frames: executable or writable, never both; sealed
    /// means never written again; every mapping belongs to a capability.
    fn check_frames(&self) -> Check {
        for (r, s) in self.slot_refs() {
            let Some(m) = s.mapping else { continue };
            let ok = s.cap.is_some_and(|c| {
                c.kind == Kind::Frame
                    && c.rights.contains(Rights::READ)
                    && (m.access != Access::Write || c.rights.contains(Rights::WRITE))
            }) && !(m.dma && m.access == Access::Exec)
                && !s.zombie;
            // An executable mapping and the ticket or grant that allowed
            // it name each other; nothing else has such a link.
            let linked = match (m.access, m.via) {
                (Access::Exec, Some(g)) => self.slot(g).is_ok_and(|g| {
                    g.runs == Some(r) && g.cap.is_some_and(|c| c.kind == Kind::ExecGrant)
                }),
                (Access::Exec, None) => false,
                (_, via) => via.is_none(),
            };
            // Device memory is mapped uncached and nothing else is.
            let typed = s
                .cap
                .and_then(|c| self.objs.get(usize::from(c.obj.0)))
                .is_some_and(|f| f.device == m.uncached);
            if !ok || !linked || !typed {
                return Err(Violation::BadMapping(r));
            }
        }
        for (r, s) in self.slot_refs() {
            let Some(f) = s.runs else { continue };
            let back = self
                .slot(f)
                .is_ok_and(|f| f.mapping.is_some_and(|m| m.via == Some(r)));
            if !back {
                return Err(Violation::BadMapping(r));
            }
        }
        // A binding is on ExecGrant capabilities only, and whatever was
        // derived from a bound capability is bound the same way.
        for (r, s) in self.slot_refs() {
            let Some(c) = s.cap else { continue };
            if (c.bound.is_some() || c.ticket.is_some()) && c.kind != Kind::ExecGrant {
                return Err(Violation::Binding(r));
            }
            if c.kind != Kind::ExecGrant {
                continue;
            }
            let above = self
                .parent_of(r)?
                .and_then(|p| self.slot(p).ok())
                .and_then(|p| p.cap);
            // A bound grant or a ticket passes on exactly what it is, and
            // nothing is both.
            let inherited = above.is_none_or(|p| {
                (p.bound.is_none() || p.bound == c.bound)
                    && (p.ticket.is_none() || p.ticket == c.ticket)
            });
            if !inherited || (c.bound.is_some() && c.ticket.is_some()) {
                return Err(Violation::Binding(r));
            }
            // A ticket is for a sealed frame, or for one that is gone.
            if let Some((frame, born)) = c.ticket {
                let o = self.objs.get(usize::from(frame.0));
                let stale = o.is_none_or(|o| o.kind != Some(Kind::Frame) || o.born != born);
                if !stale && !self.is_sealed(frame) {
                    return Err(Violation::Endorsement(r));
                }
            }
        }
        for (i, o) in self.objs.iter().enumerate() {
            let id = obj_id(i);
            if o.born >= self.clock {
                return Err(Violation::FrameAccounting(id));
            }
            // Control objects come from boot and from nowhere else.
            if o.kind.is_some_and(Kind::is_control) && o.parent.is_some() {
                return Err(Violation::ControlObject(id));
            }
            if o.kind.is_some_and(|k| k != Kind::Untyped) && !o.zeroed && !o.device {
                return Err(Violation::NotZeroed(id));
            }
            // What the kernel publishes is its own to write and
            // nobody else's: no path makes one after boot.
            if o.published
                && (o.kind != Some(Kind::Frame)
                    || o.parent.is_some()
                    || o.device
                    || o.sealed
                    || o.executors != 0
                    || o.cpu_writers != 0
                    || o.dma_writers != 0)
            {
                return Err(Violation::Published(id));
            }
            if let Some(kind) = o.kind {
                let from = o.parent.and_then(|p| self.objs.get(usize::from(p.0)));
                let inherited = from.is_none_or(|p| p.device == o.device);
                let plain = !o.sealed
                    && o.executors == 0
                    && o.dma_writers == 0
                    && o.cpu_writers == 0
                    && !o.zeroed;
                let fits = matches!(kind, Kind::Untyped) || (kind == Kind::Frame && plain);
                if !inherited || (o.device && !fits) {
                    return Err(Violation::Device(id));
                }
            }
            if let Some((f, born, _)) = o.trap {
                let frame = self.objs.get(usize::from(f.0));
                let stubs = frame.is_none_or(|p| {
                    p.born != born
                        || (p.kind == Some(Kind::Frame)
                            && p.sealed
                            && !p.device
                            && p.bits == crate::state::FRAME_BITS)
                });
                if o.kind != Some(Kind::AddressSpace) || !stubs {
                    return Err(Violation::TrapPage(id));
                }
            }
            self.check_table(id, o)?;
            self.check_thread(id, o)?;
            self.check_device(id, o)?;
            self.check_handler(id, o)?;
            let count = |access: Access, dma: bool| {
                let n = self
                    .slot_refs()
                    .filter(|(_, s)| {
                        s.cap.is_some_and(|c| c.obj == id)
                            && s.mapping
                                .is_some_and(|m| m.access == access && m.dma == dma)
                    })
                    .count();
                u32::try_from(n).ok()
            };
            if o.kind != Some(Kind::Frame) {
                let clean = !o.sealed
                    && o.cpu_writers == 0
                    && o.dma_writers == 0
                    && o.executors == 0
                    && o.version == 0
                    && o.sealed_version == 0
                    && o.exec_version == 0;
                if !clean {
                    return Err(Violation::FrameAccounting(id));
                }
                continue;
            }
            // A frame of device memory counts nothing (checked above),
            // and is mapped for data into an address space only.
            if o.device {
                if count(Access::Write, true) != Some(0) || count(Access::Exec, false) != Some(0) {
                    return Err(Violation::Device(id));
                }
                continue;
            }
            // A thread's message buffer is written by the kernel and
            // counts as one mapping to write (kernel spec §6.1.3).
            let buffers = (0..OBJS)
                .filter_map(|n| u16::try_from(n).ok())
                .filter(|n| self.thread_buffer(ObjId(*n)) == Some(id))
                .count();
            let written = count(Access::Write, false)
                .zip(u32::try_from(buffers).ok())
                .and_then(|(maps, buffers)| maps.checked_add(buffers));
            if written != Some(o.cpu_writers)
                || count(Access::Write, true) != Some(o.dma_writers)
                || count(Access::Exec, false) != Some(o.executors)
            {
                return Err(Violation::FrameAccounting(id));
            }
            let writable = o.cpu_writers != 0 || o.dma_writers != 0;
            if o.executors != 0 && writable {
                return Err(Violation::WritableAndExecutable(id));
            }
            if o.executors != 0 && o.version != o.exec_version {
                return Err(Violation::ExecutableChanged(id));
            }
            if o.sealed && (writable || o.version != o.sealed_version) {
                return Err(Violation::SealBroken(id));
            }
        }
        Ok(())
    }

    /// Revocation is complete. From the moment a revoke begins on a
    /// capability to an object, no capability to that object, or to anything
    /// made from its memory, is created anywhere. So what the revoke has to
    /// remove can only shrink, and when it ends nothing derived from the
    /// revoked capability is left.
    fn check_revokes(&self) -> Check {
        // A revoke that names a thread is that thread's revoke.
        for (r, s) in self.slot_refs() {
            let Some((t, born)) = s.revoker else {
                continue;
            };
            let owned = self.objs.get(usize::from(t.0)).is_some_and(|o| {
                o.kind == Some(Kind::Thread) && o.born == born && o.revoking == Some(r)
            });
            if !s.revoking || !owned {
                return Err(Violation::Thread(t));
            }
        }
        for (_, s) in self.slot_refs().filter(|(_, s)| s.revoking) {
            let Some(cap) = s.cap else { continue };
            for (r, other) in self.slot_refs() {
                let young = other
                    .cap
                    .is_some_and(|c| other.born >= s.mark && self.made_from(c.obj, cap.obj));
                if young {
                    return Err(Violation::DerivedDuringRevoke(r));
                }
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
    use crate::state::{Obj, CNODE_BITS};

    type S = State<8, 6>;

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
        s.retype(u, Kind::Endpoint, 0, &[root(2)]).unwrap();
        s.copy(root(2), root(3), Rights::READ).unwrap();
        s.retype(u, Kind::Frame, 0, &[root(4)]).unwrap();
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
        assert!(matches!(s.check(), Err(Violation::LinkMismatch(_))));
    }

    #[test]
    fn a_sibling_loop_is_caught() {
        let mut s = sample();
        // Slots 4 and 2 are siblings under the untyped; tie them in a ring.
        s.slots[0][1].first_child = None;
        s.slots[0][1].last_child = None;
        s.slots[0][4].prev = Some(root(2));
        s.slots[0][4].prev_is_parent = false;
        s.slots[0][2].next = Some(root(4));
        s.slots[0][2].next_is_parent = false;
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
        // One unit past where the last object begins: it reaches beyond.
        s.objs[1].watermark = s.objs[3].base - s.objs[1].base + 1;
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
    fn a_dying_object_outside_any_destruction_is_caught() {
        let mut s = sample();
        s.objs[3].dying = true;
        assert_eq!(s.check(), Err(Violation::Destruction(ObjId(3))));
    }

    /// A CNode in slot 5 whose delete was preempted at once: a zombie.
    fn with_zombie() -> S {
        let mut s = sample();
        s.retype(S::BOOT_UNTYPED_SLOT, Kind::CNode, 0, &[root(5)])
            .unwrap();
        assert_eq!(s.delete(root(5), 1), Ok(Progress::Preempted));
        assert_eq!(s.is_zombie(root(5)), Ok(true));
        s.check().unwrap();
        s
    }

    #[test]
    fn a_zombie_that_is_not_marked_is_caught() {
        let mut s = with_zombie();
        s.slots[0][5].zombie = false;
        assert_eq!(s.check(), Err(Violation::Zombie(root(5))));
        let mut s = sample();
        s.slots[0][4].zombie = true;
        assert_eq!(s.check(), Err(Violation::Zombie(root(4))));
    }

    #[test]
    fn a_member_on_no_list_and_a_member_on_two_are_caught() {
        // A dying CNode with no capability must be on exactly one list.
        let mut s = with_zombie();
        s.objs[5] = Obj {
            kind: Some(Kind::CNode),
            zeroed: true,
            base: 1 << 40,
            bits: CNODE_BITS,
            dying: true,
            ..Obj::FREE
        };
        assert_eq!(s.check(), Err(Violation::Destruction(ObjId(5))));
        s.objs[4].head = Some(ObjId(5));
        s.objs[4].tail = Some(ObjId(5));
        s.check().unwrap();
        s.objs[4].tail = None;
        assert_eq!(s.check(), Err(Violation::Destruction(ObjId(4))));
    }

    #[test]
    fn a_capability_behind_the_destruction_cursor_is_caught() {
        let mut s = with_zombie();
        s.objs[4].scan = 3;
        s.check().unwrap();
        // A second capability to the root CNode, behind the cursor.
        s.slots[4][1] = s.slots[0][0];
        s.objs[0].caps += 1;
        assert_eq!(s.check(), Err(Violation::Scan(ObjId(4))));
    }

    #[test]
    fn a_capability_no_revoke_can_reach_is_caught() {
        // The frame in slot 4 is the untyped capability's first child.
        let mut s = sample();
        s.slots[0][1].first_child = Some(root(2));
        s.slots[0][2].prev = Some(S::BOOT_UNTYPED_SLOT);
        s.slots[0][2].prev_is_parent = true;
        s.slots[0][4].prev = None;
        s.slots[0][4].prev_is_parent = false;
        s.slots[0][4].next = None;
        assert_eq!(s.check(), Err(Violation::Orphan(root(4))));
    }

    #[test]
    fn a_wrong_revoke_count_is_caught() {
        let mut s = sample();
        s.objs[2].revokes = 1;
        assert_eq!(s.check(), Err(Violation::RevokeCount(ObjId(2))));
    }

    #[test]
    fn a_capability_made_during_a_revoke_is_caught() {
        let mut s = sample();
        s.copy(root(2), root(5), Rights::READ).unwrap();
        // One step: the newer copy goes, the mark stays up.
        assert_eq!(s.revoke(root(2), 1), Ok(Progress::Preempted));
        s.check().unwrap();
        // Pretend the copy in slot 3 was made after the revoke began.
        s.slots[0][3].born = s.clock;
        s.clock += 1;
        assert_eq!(s.check(), Err(Violation::DerivedDuringRevoke(root(3))));
    }

    #[test]
    fn a_revoke_mark_without_the_right_is_caught() {
        let mut s = sample();
        // Slot 3 is a read-only copy: it may not revoke.
        s.slots[0][3].revoking = true;
        s.slots[0][3].mark = s.clock;
        s.clock += 1;
        s.objs[2].revokes = 1;
        assert_eq!(s.check(), Err(Violation::RevokeMark(root(3))));
    }

    #[test]
    fn a_depth_bound_that_does_not_grow_is_caught() {
        let mut s = sample();
        s.slots[0][3].depth = s.slots[0][2].depth;
        assert_eq!(s.check(), Err(Violation::Depth(root(3))));
    }

    #[test]
    fn a_child_older_than_its_parent_is_caught() {
        let mut s = sample();
        s.slots[0][3].born = s.slots[0][2].born;
        assert_eq!(s.check(), Err(Violation::Stamp(root(3))));
    }

    #[test]
    fn an_object_under_the_wrong_untyped_is_caught() {
        // An endpoint made from an inner untyped, hung under the outer one:
        // revoking the inner untyped would miss it.
        let mut s = S::boot(16).unwrap();
        let u = S::BOOT_UNTYPED_SLOT;
        s.retype(u, Kind::Untyped, 10, &[root(2)]).unwrap();
        s.retype(root(2), Kind::Endpoint, 0, &[root(3)]).unwrap();
        s.check().unwrap();
        s.slots[0][2].first_child = None;
        s.slots[0][2].last_child = None;
        s.slots[0][2].next = Some(root(3));
        s.slots[0][2].next_is_parent = false;
        s.slots[0][3].prev = Some(root(2));
        s.slots[0][3].prev_is_parent = false;
        s.slots[0][3].next = Some(u);
        s.slots[0][3].next_is_parent = true;
        s.slots[0][1].last_child = Some(root(3));
        assert_eq!(s.check(), Err(Violation::BadDerivation(root(3))));
    }

    #[test]
    fn overlapping_boot_objects_are_caught() {
        let mut s = S::boot(16).unwrap();
        s.objs[1].base = 0;
        assert!(
            matches!(s.check(), Err(Violation::Overlap(..))),
            "{:?}",
            s.check()
        );
    }

    #[test]
    fn an_object_that_was_not_zeroed_is_caught() {
        let mut s = sample();
        let frame = s.slots[0][4].cap.unwrap().obj;
        s.objs[usize::from(frame.0)].zeroed = false;
        assert_eq!(s.check(), Err(Violation::NotZeroed(frame)));
    }

    #[test]
    fn a_control_object_made_from_untyped_memory_is_caught() {
        let mut s = sample();
        // The frame in slot 4, turned into a grant where it lies.
        let frame = s.slots[0][4].cap.unwrap().obj;
        s.objs[usize::from(frame.0)].kind = Some(Kind::ExecGrant);
        s.slots[0][4].cap.as_mut().unwrap().kind = Kind::ExecGrant;
        assert_eq!(s.check(), Err(Violation::ControlObject(frame)));
    }

    #[test]
    fn a_binding_that_is_lost_or_misplaced_is_caught() {
        let mut s = S::boot_full(16).unwrap();
        let u = S::BOOT_UNTYPED_SLOT;
        s.retype(u, Kind::AddressSpace, 0, &[root(2)]).unwrap();
        s.bind_grant(S::exec_grant_slot(), root(2), root(3))
            .unwrap();
        s.delete(S::iommu_control_slot(), 100).unwrap();
        s.copy(root(3), root(4), Rights::ALL).unwrap();
        s.check().unwrap();
        let binding = s.slots[0][3].cap.unwrap().bound;
        s.slots[0][4].cap.as_mut().unwrap().bound = None;
        assert_eq!(s.check(), Err(Violation::Binding(root(4))));
        s.slots[0][4].cap.as_mut().unwrap().bound = binding;
        s.check().unwrap();
        s.slots[0][2].cap.as_mut().unwrap().bound = binding;
        assert_eq!(s.check(), Err(Violation::Binding(root(2))));
    }

    #[test]
    fn a_ticket_for_an_unsealed_frame_is_caught() {
        let mut s = S::boot_full(16).unwrap();
        let u = S::BOOT_UNTYPED_SLOT;
        s.retype(u, Kind::Frame, 0, &[root(2)]).unwrap();
        s.seal(root(2)).unwrap();
        s.endorse(root(2), S::exec_grant_slot(), root(3)).unwrap();
        s.check().unwrap();
        let frame = s.slots[0][2].cap.unwrap().obj;
        s.objs[usize::from(frame.0)].sealed = false;
        assert_eq!(s.check(), Err(Violation::Endorsement(root(3))));
    }

    #[test]
    fn a_fifth_level_of_tables_and_a_wrong_memory_type_are_caught() {
        type W = State<10, 8>;
        let at = |index: u16| SlotRef {
            cnode: W::ROOT_CNODE,
            index,
        };
        let mut s = W::boot(16).unwrap();
        let u = W::BOOT_UNTYPED_SLOT;
        s.retype(u, Kind::AddressSpace, 0, &[at(2)]).unwrap();
        s.retype(u, Kind::PageTable, 0, &[at(3), at(4), at(5), at(6)])
            .unwrap();
        s.retype(u, Kind::PageTable, 0, &[at(7)]).unwrap();
        let obj = |s: &W, i: u16| s.slots[0][usize::from(i)].cap.unwrap().obj;
        s.map_table(at(3), at(2)).unwrap();
        s.map_lower_table(at(4), at(2)).unwrap();
        s.map_table_under(at(5), at(2), obj(&s, 4)).unwrap();
        s.map_table_under(at(6), at(2), obj(&s, 5)).unwrap();
        s.check().unwrap();
        let good = s.clone();
        // A fifth table below the fourth, with the counts made to agree.
        let (fourth, fifth) = (obj(&s, 6), obj(&s, 7));
        let born = s.objs[usize::from(fourth.0)].born;
        s.objs[usize::from(fifth.0)].installed = Some((fourth, born));
        s.objs[usize::from(fourth.0)].tables = 1;
        assert_eq!(s.check(), Err(Violation::TableAccounting(fifth)));

        // Ordinary memory mapped uncached.
        let mut s = good;
        s.delete(at(7), 100).unwrap();
        s.retype(u, Kind::Frame, 0, &[at(7)]).unwrap();
        s.map(at(7), at(2), crate::state::Access::Read, None)
            .unwrap();
        s.check().unwrap();
        s.slots[0][7].mapping.as_mut().unwrap().uncached = true;
        assert_eq!(s.check(), Err(Violation::BadMapping(at(7))));
    }

    /// An object may hang below a capability to memory further up than
    /// its own untyped object, or below none, only when that untyped
    /// object was set adrift by a destruction from other memory. The
    /// same trees without the mark are a bad derivation and an orphan.
    #[test]
    fn an_object_above_its_own_memory_is_caught_unless_that_memory_is_adrift() {
        type W = State<12, 8>;
        let at = |index| SlotRef {
            cnode: W::ROOT_CNODE,
            index,
        };
        let world = || {
            let mut s = W::boot(20).unwrap();
            s.retype(W::BOOT_UNTYPED_SLOT, Kind::Untyped, 14, &[at(2), at(3)])
                .unwrap();
            s.retype(at(2), Kind::CNode, 0, &[at(4)]).unwrap();
            let holder = s.cap(at(4)).unwrap().unwrap().obj;
            (s, holder)
        };
        // The only capability to a piece of the second memory, in a
        // CNode of the first, with an object made through it.
        let (mut s, holder) = world();
        s.retype(at(3), Kind::Untyped, 10, &[at(5)]).unwrap();
        let piece = s.cap(at(5)).unwrap().unwrap().obj;
        let inside = SlotRef {
            cnode: holder,
            index: 2,
        };
        s.move_cap(at(5), inside).unwrap();
        s.retype(inside, Kind::Endpoint, 0, &[at(5)]).unwrap();
        assert_eq!(s.delete(at(4), 1000), Ok(Progress::Done));
        s.check().unwrap();
        assert!(s.objs[usize::from(piece.0)].adrift);
        s.objs[usize::from(piece.0)].adrift = false;
        assert_eq!(s.check(), Err(Violation::BadDerivation(at(5))));

        // The capability to the memory made at boot cannot get there:
        // it has nothing above it to hand its objects to.
        let (mut s, holder) = world();
        let inside = SlotRef {
            cnode: holder,
            index: 2,
        };
        let before = s.clone();
        assert_eq!(
            s.move_cap(W::BOOT_UNTYPED_SLOT, inside),
            Err(crate::state::Error::BadArgument)
        );
        assert!(s == before);
        // Within the CNode made at boot it moves, and an owner's copy
        // goes anywhere.
        s.move_cap(W::BOOT_UNTYPED_SLOT, at(7)).unwrap();
        s.copy_owner(at(7), inside, Rights::ALL).unwrap();
        s.check().unwrap();
        // A tree made to look as if it had been dropped there is an
        // orphan, adrift or not.
        let (mut s, _) = world();
        let boot = usize::from(W::BOOT_UNTYPED.0);
        s.objs[boot].adrift = true;
        s.slots[0][1].cap = None;
        s.slots[0][1].first_child = None;
        s.slots[0][1].last_child = None;
        s.objs[boot].caps = 0;
        for index in [2, 3] {
            let x = &mut s.slots[0][index];
            if x.prev_is_parent {
                x.prev = None;
                x.prev_is_parent = false;
            }
            if x.next_is_parent {
                x.next = None;
                x.next_is_parent = false;
            }
        }
        assert!(matches!(s.check(), Err(Violation::Orphan(_))));

        // The mark goes when the last object made from the memory does,
        // here with a second capability keeping the memory itself.
        let (mut s, holder) = world();
        s.retype(at(3), Kind::Untyped, 10, &[at(5)]).unwrap();
        let piece = usize::from(s.cap(at(5)).unwrap().unwrap().obj.0);
        s.copy_owner(at(5), at(6), Rights::ALL).unwrap();
        let inside = SlotRef {
            cnode: holder,
            index: 2,
        };
        s.move_cap(at(5), inside).unwrap();
        s.retype(inside, Kind::Endpoint, 0, &[at(5)]).unwrap();
        assert_eq!(s.delete(at(4), 1000), Ok(Progress::Done));
        s.check().unwrap();
        assert!(s.objs[piece].adrift && s.objs[piece].caps == 1);
        // The surviving capability still makes objects, below itself.
        s.retype(at(6), Kind::Endpoint, 0, &[at(7)]).unwrap();
        s.check().unwrap();
        assert_eq!(s.delete(at(7), 1000), Ok(Progress::Done));
        assert!(s.objs[piece].adrift);
        assert_eq!(s.delete(at(5), 1000), Ok(Progress::Done));
        assert!(!s.objs[piece].adrift && s.objs[piece].kind == Some(Kind::Untyped));
        s.check().unwrap();
        // What is made from it now sits below its own capability again.
        s.retype(at(6), Kind::Endpoint, 0, &[at(5)]).unwrap();
        s.check().unwrap();
    }

    #[test]
    fn headers_that_do_not_cover_the_objects_are_caught() {
        // Two objects from the boot untyped: two headers of 64 units.
        let mut s = sample();
        assert_eq!(s.objs[1].headers, 128);
        s.objs[1].headers = 64;
        assert_eq!(s.check(), Err(Violation::UntypedAccounting(ObjId(1))));
        // Half a header.
        s.objs[1].headers = 160;
        assert_eq!(s.check(), Err(Violation::UntypedAccounting(ObjId(1))));
        // Headers reaching down into what was handed out.
        s.objs[1].headers = (1 << 16) - s.objs[1].watermark + 64;
        assert_eq!(s.check(), Err(Violation::UntypedAccounting(ObjId(1))));
        // Headers on something that is not untyped memory.
        let mut s = sample();
        s.objs[2].headers = 64;
        assert_eq!(s.check(), Err(Violation::UntypedAccounting(ObjId(2))));
    }

    #[test]
    fn a_stale_free_entry_is_caught() {
        let mut s = sample();
        s.objs[7].bits = 4;
        assert_eq!(s.check(), Err(Violation::FreeNotClean(ObjId(7))));
    }
}
