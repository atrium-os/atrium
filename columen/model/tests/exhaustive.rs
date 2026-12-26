//! Every sequence of a few operations, with every argument from a small
//! fixed set, on a small capability space: each reachable state is checked
//! against every invariant.
//!
//! This is the bounded, exhaustive check that the Kani harnesses were meant
//! to give. Kani could not finish them: with any symbolic argument the
//! whole-state invariant check exhausts 14 GB before the solver starts
//! (first Kani run, finding K-1). Enumerating the same space in plain Rust
//! takes seconds, and reaches further. It is a test and not a proof, but it
//! is complete within its bounds, which are stated here and asserted below.
#![allow(
    // The model's states are large and these tests hold several by
    // value; the gate gives test threads the stack for it.
    clippy::large_unopt_stack_frames,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]

use std::collections::HashSet;

use columen_model::{Access, Error, Kind, ObjId, Progress, Rights, SlotRef, State};

const BIG: u32 = 1_000_000;

const fn at(cnode: u16, index: u16) -> SlotRef {
    SlotRef {
        cnode: ObjId(cnode),
        index,
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Retype(SlotRef, Kind, u8, SlotRef),
    RetypeTwo(SlotRef, SlotRef, SlotRef),
    Copy(SlotRef, SlotRef, Rights),
    CopyOwner(SlotRef, SlotRef, Rights),
    Mint(SlotRef, SlotRef),
    Move(SlotRef, SlotRef),
    Delete(SlotRef, u32),
    Revoke(SlotRef, u32),
    Abort(SlotRef),
    Map(SlotRef, SlotRef, Access, Option<SlotRef>),
    Unmap(SlotRef),
    Seal(SlotRef),
    Store(SlotRef),
    Bind(SlotRef, SlotRef, SlotRef),
    Endorse(SlotRef, SlotRef, SlotRef),
    MakeDomain(SlotRef, SlotRef, SlotRef),
    MapTable(SlotRef, SlotRef),
    UnmapTable(SlotRef),
    /// A writable mapping one level down: the third slot holds a
    /// capability to the table that stands for the address. (The kernel
    /// call takes an address and needs no such capability.)
    MapUnder(SlotRef, SlotRef, SlotRef),
    /// A table installed one level down in a space.
    MapLower(SlotRef, SlotRef),
    /// The page of trap stubs of a space, with or without dispatch.
    SetTrap(SlotRef, SlotRef, bool),
}

const KINDS: usize = 20;

fn label(op: Op) -> usize {
    match op {
        Op::Retype(..) | Op::RetypeTwo(..) => 0,
        Op::Copy(..) => 1,
        Op::CopyOwner(..) => 2,
        Op::Mint(..) => 3,
        Op::Move(..) => 4,
        Op::Delete(..) => 5,
        Op::Revoke(..) => 6,
        Op::Abort(..) => 7,
        Op::Map(..) => 8,
        Op::Unmap(..) => 9,
        Op::Seal(..) => 10,
        Op::Store(..) => 11,
        Op::Bind(..) => 12,
        Op::Endorse(..) => 13,
        Op::MakeDomain(..) => 14,
        Op::MapTable(..) => 15,
        Op::UnmapTable(..) => 16,
        Op::MapUnder(..) => 17,
        Op::MapLower(..) => 18,
        Op::SetTrap(..) => 19,
    }
}

const READ_WRITE: Rights = Rights::READ.union(Rights::WRITE);
const MASKS: [Rights; 5] = [
    Rights::ALL,
    Rights::READ,
    Rights::WRITE,
    READ_WRITE,
    Rights::NONE,
];
const OWNER_MASKS: [Rights; 4] = [
    Rights::ALL,
    Rights::READ.union(Rights::REVOKE),
    Rights::WRITE.union(Rights::REVOKE),
    Rights::REVOKE,
];

/// Every operation with every argument from the fixed sets.
fn universe(slots: &[SlotRef]) -> Vec<Op> {
    let mut ops = Vec::new();
    let made = [
        (Kind::Untyped, 10),
        (Kind::CNode, 0),
        (Kind::Endpoint, 0),
        (Kind::Frame, 0),
        // A frame of two pages: frames come in every power of two.
        (Kind::Frame, 13),
        (Kind::AddressSpace, 0),
        // Translation tables are objects too, and never frames.
        (Kind::PageTable, 0),
        // Refused, always: authority is not made from memory.
        (Kind::ExecGrant, 0),
        (Kind::DmaDomain, 0),
    ];
    for &a in slots {
        for budget in [1, 2, BIG] {
            ops.push(Op::Delete(a, budget));
            ops.push(Op::Revoke(a, budget));
        }
        ops.push(Op::Abort(a));
        ops.push(Op::Unmap(a));
        ops.push(Op::Seal(a));
        ops.push(Op::Store(a));
        ops.push(Op::UnmapTable(a));
        for &b in slots {
            for (kind, bits) in made {
                ops.push(Op::Retype(a, kind, bits, b));
            }
            // Every mask that matters to a rule: an owner's rule needs
            // WRITE and REVOKE, so there must be capabilities with only
            // one of the two (review finding C9-1).
            for mask in MASKS {
                ops.push(Op::Copy(a, b, mask));
            }
            for mask in OWNER_MASKS {
                ops.push(Op::CopyOwner(a, b, mask));
            }
            ops.push(Op::Mint(a, b));
            ops.push(Op::Move(a, b));
            ops.push(Op::MapTable(a, b));
            ops.push(Op::MapLower(a, b));
            for dispatch in [false, true] {
                ops.push(Op::SetTrap(a, b, dispatch));
            }
            for access in [Access::Read, Access::Write] {
                ops.push(Op::Map(a, b, access, None));
            }
            ops.push(Op::Map(a, b, Access::Exec, None));
            for &c in slots {
                ops.push(Op::RetypeTwo(a, b, c));
                ops.push(Op::Map(a, b, Access::Exec, Some(c)));
                ops.push(Op::Bind(a, b, c));
                ops.push(Op::Endorse(a, b, c));
                ops.push(Op::MakeDomain(a, b, c));
                ops.push(Op::MapUnder(a, b, c));
            }
        }
    }
    ops
}

fn apply<const O: usize, const C: usize>(s: &mut State<O, C>, op: Op) -> Result<Progress, Error> {
    let done = |r: Result<(), Error>| r.map(|()| Progress::Done);
    match op {
        Op::Retype(u, kind, bits, d) => done(s.retype(u, kind, bits, &[d])),
        Op::RetypeTwo(u, d, e) => done(s.retype(u, Kind::Endpoint, 0, &[d, e])),
        Op::Copy(a, b, rights) => done(s.copy(a, b, rights)),
        Op::CopyOwner(a, b, mask) => done(s.copy_owner(a, b, mask)),
        Op::Mint(a, b) => done(s.mint(a, b, Rights::ALL, 1)),
        Op::Move(a, b) => done(s.move_cap(a, b)),
        Op::Delete(a, budget) => s.delete(a, budget),
        Op::Revoke(a, budget) => s.revoke(a, budget),
        Op::Abort(a) => done(s.abort_revoke(a)),
        Op::Map(f, sp, access, grant) => done(s.map(f, sp, access, grant)),
        Op::Unmap(f) => done(s.unmap(f)),
        Op::Seal(f) => done(s.seal(f)),
        Op::Store(f) => done(s.store(f)),
        Op::Bind(g, sp, d) => done(s.bind_grant(g, sp, d)),
        Op::Endorse(f, g, d) => done(s.endorse(f, g, d)),
        Op::MakeDomain(u, c, d) => done(s.make_dma_domain(u, c, d)),
        Op::MapTable(t, sp) => done(s.map_table(t, sp)),
        Op::MapLower(t, sp) => done(s.map_lower_table(t, sp)),
        Op::UnmapTable(t) => done(s.unmap_table(t)),
        Op::SetTrap(sp, f, dispatch) => done(s.set_trap_page(sp, f, dispatch)),
        Op::MapUnder(f, sp, t) => {
            let under = s.cap(t)?.ok_or(Error::EmptySlot)?.obj;
            done(s.map_at(f, sp, Some(under), Access::Write, None))
        }
    }
}

/// Rules about who may do what, which no invariant of a single state can
/// express: they are properties of a step. `before` is the state the
/// operation succeeded on.
fn step_rules<const O: usize, const C: usize>(
    before: &State<O, C>,
    op: Op,
    after: &State<O, C>,
) -> Result<(), &'static str> {
    let held = |s: &State<O, C>, r: SlotRef| s.cap(r).ok().flatten();
    let owner = Rights::WRITE.union(Rights::REVOKE);
    let device = |s: &State<O, C>, r: SlotRef| held(s, r).is_some_and(|c| s.is_device(c.obj));
    let owns = |r: SlotRef| held(before, r).is_some_and(|c| c.rights.contains(owner));
    let has =
        |r: SlotRef, rights: Rights| held(before, r).is_some_and(|c| c.rights.contains(rights));
    // The page of trap stubs of an address space: registered by the
    // call for it and by nothing else, and never changed or taken
    // back while the address space is the same object.
    for id in (0..O).filter_map(|i| u16::try_from(i).ok()).map(ObjId) {
        let (Ok(was), Ok(is)) = (before.obj_view(id), after.obj_view(id)) else {
            return Err("an object that cannot be looked at");
        };
        let same = was.kind.is_some() && is.kind == was.kind && is.born == was.born;
        if was.trap.is_some() && same && is.trap != was.trap {
            return Err("a trap page changed or taken back");
        }
        let named = |sp: SlotRef| held(before, sp).is_some_and(|c| c.obj == id);
        if is.trap.is_some()
            && !(same && was.trap.is_some())
            && !matches!(op, Op::SetTrap(sp, ..) if named(sp))
        {
            return Err("a trap page that no call registered");
        }
    }
    match op {
        Op::SetTrap(sp, f, dispatch) => {
            let (Some(sc), Some(fc)) = (held(before, sp), held(before, f)) else {
                return Err("a trap page of nothing");
            };
            if sc.kind != Kind::AddressSpace || fc.kind != Kind::Frame {
                return Err("a trap page that is no frame, or of no address space");
            }
            if !sc.rights.contains(owner) || !fc.rights.contains(Rights::READ) {
                return Err("a trap page registered without owning the space or reading the frame");
            }
            if !before.is_sealed(fc.obj) || before.is_device(fc.obj) {
                return Err("a trap page that is not sealed");
            }
            let mapped = before
                .recorded_mapping(f)
                .is_some_and(|(m, _)| m.space == sc.obj && m.access == Access::Exec && !m.dma);
            let top = before.table_of(sc.obj);
            let reached = before.recorded_mapping(f).is_some_and(|(m, _)| {
                top == Some(m.table) || (top.is_some() && before.table_parent(m.table) == top)
            });
            if !mapped || !reached {
                return Err("a trap page that its capability does not map executable there");
            }
            let (Ok(was), Ok(is), Ok(frame)) = (
                before.obj_view(sc.obj),
                after.obj_view(sc.obj),
                before.obj_view(fc.obj),
            ) else {
                return Err("a trap page of something that cannot be looked at");
            };
            if was.trap.is_some() || is.trap != Some((fc.obj, frame.born, dispatch)) {
                return Err("a second trap page, or not the one that was named");
            }
        }
        Op::Copy(src, dst, _) | Op::Mint(src, dst) | Op::CopyOwner(src, dst, _) => {
            let (Some(a), Some(b)) = (held(before, src), held(after, dst)) else {
                return Err("a copy that is not there");
            };
            if !b.rights.subset_of(a.rights) {
                return Err("a copy with more rights than its source");
            }
            if !matches!(op, Op::CopyOwner(..)) && b.rights.contains(Rights::REVOKE) {
                return Err("a plain copy carries the owner's right");
            }
            if (b.obj, b.kind, b.bound, b.ticket) != (a.obj, a.kind, a.bound, a.ticket) {
                return Err("a copy that names something else than its source");
            }
        }
        Op::Retype(u, ..) | Op::RetypeTwo(u, ..) | Op::MakeDomain(u, ..) if !owns(u) => {
            return Err("an object made by someone who does not own the memory");
        }
        // Device memory becomes device frames and smaller device memory.
        Op::Retype(u, _, _, dst) | Op::RetypeTwo(u, dst, _) | Op::MakeDomain(u, _, dst)
            if device(before, u) =>
        {
            let made = held(after, dst);
            if !made.is_some_and(|c| {
                matches!(c.kind, Kind::Frame | Kind::Untyped) && after.is_device(c.obj)
            }) {
                return Err("something made from device memory that is not device memory");
            }
        }
        Op::Retype(_, _, _, dst) if held(after, dst).is_some_and(|c| after.is_device(c.obj)) => {
            return Err("device memory made from memory that is not a device's");
        }
        Op::Seal(f) if device(before, f) => return Err("a device frame sealed"),
        Op::Map(f, _, Access::Exec, _) if device(before, f) => {
            return Err("a device frame mapped executable");
        }
        Op::MakeDomain(_, c, _)
            if !held(before, c).is_some_and(|c| {
                c.kind == Kind::IommuControl && c.rights.contains(Rights::WRITE)
            }) =>
        {
            return Err("a DMA domain made without the IOMMU control capability");
        }
        Op::Seal(f) if !owns(f) => return Err("a frame sealed by someone who does not own it"),
        Op::Seal(f) if held(before, f).is_some_and(|c| c.kind != Kind::Frame) => {
            return Err("something sealed that is not a frame");
        }
        Op::Bind(g, sp, _) if !owns(g) || !has(sp, Rights::WRITE) => {
            return Err("a grant bound by someone who does not own it or cannot write the space");
        }
        Op::Revoke(r, _) if !has(r, Rights::REVOKE) => {
            return Err("a revoke without the owner's right");
        }
        Op::Endorse(f, g, dst) => {
            let (Some(fc), Some(gc), Some(t)) =
                (held(before, f), held(before, g), held(after, dst))
            else {
                return Err("an endorsement that is not there");
            };
            if !before.is_sealed(fc.obj) {
                return Err("a ticket for a frame that is not sealed");
            }
            if !fc.rights.contains(Rights::READ) || !gc.rights.contains(Rights::READ) {
                return Err("an endorsement without the read right on the frame and the grant");
            }
            if gc.kind != Kind::ExecGrant || gc.bound.is_some() || gc.ticket.is_some() {
                return Err("an endorsement through something that is not an unbound grant");
            }
            if t.ticket.map(|(obj, _)| obj) != Some(fc.obj) || t.rights != Rights::READ {
                return Err("a ticket that does not name the endorsed frame, read only");
            }
        }
        Op::Map(..) | Op::MapUnder(..) => {
            let (f, sp, access, grant, under) = match op {
                Op::Map(f, sp, access, grant) => (f, sp, access, grant, None),
                Op::MapUnder(f, sp, t) => (f, sp, Access::Write, None, Some(t)),
                _ => return Err("unreachable"),
            };
            let (Some(fc), Some(sc)) = (held(before, f), held(before, sp)) else {
                return Err("a mapping of nothing");
            };
            if !fc.rights.contains(Rights::READ) || !sc.rights.contains(Rights::WRITE) {
                return Err("a mapping without read on the frame and write on the space");
            }
            if fc.kind != Kind::Frame || !matches!(sc.kind, Kind::AddressSpace | Kind::DmaDomain) {
                return Err("a mapping of something that is not a frame, or into no space");
            }
            // The kernel makes no table: the entry goes into the one that
            // was installed, and that table counts it.
            let Some(top) = before.table_of(sc.obj) else {
                return Err("a mapping into a space with no page table");
            };
            // One level down, the table is one installed in the top
            // table of this space.
            let table = match under {
                None => top,
                Some(t) => {
                    let Some(tc) = held(before, t) else {
                        return Err("a mapping at an address named by nothing");
                    };
                    if tc.kind != Kind::PageTable || before.table_parent(tc.obj) != Some(top) {
                        return Err("a mapping under a table that is not in this space");
                    }
                    tc.obj
                }
            };
            let entries = |s: &State<O, C>| s.table_entries(table);
            if after.mapping(f).ok().flatten().map(|m| m.table) != Some(table)
                || entries(after) != entries(before).and_then(|n| n.checked_add(1))
            {
                return Err("a mapping that is not an entry of the space's table");
            }
            let sealed = before.is_sealed(fc.obj);
            let writes = fc.rights.contains(Rights::WRITE);
            match access {
                Access::Read => {}
                Access::Write if sealed || !writes => {
                    return Err("a writable mapping of a sealed frame, or without the write right");
                }
                Access::Write => {}
                Access::Exec => {
                    let Some(gc) = grant.and_then(|g| held(before, g)) else {
                        return Err("an executable mapping with no grant");
                    };
                    let ticket = gc.ticket.map(|(obj, _)| obj) == Some(fc.obj);
                    let bound = gc.bound.map(|(obj, _)| obj) == Some(sc.obj) && (sealed || writes);
                    if gc.kind != Kind::ExecGrant
                        || !gc.rights.contains(Rights::READ)
                        || !(ticket || bound)
                    {
                        return Err(
                            "an executable mapping without a readable ticket for this frame \
                             or a grant bound to this space",
                        );
                    }
                }
            }
        }
        Op::MapTable(t, sp) | Op::MapLower(t, sp) => {
            let (Some(tc), Some(sc)) = (held(before, t), held(before, sp)) else {
                return Err("a table installed from nothing, or into nothing");
            };
            if tc.kind != Kind::PageTable
                || !matches!(sc.kind, Kind::AddressSpace | Kind::DmaDomain)
            {
                return Err("something installed that is not a table, or into no space");
            }
            if !tc.rights.contains(Rights::WRITE) || !sc.rights.contains(Rights::WRITE) {
                return Err("a table installed without write on the table and the space");
            }
            if before.table_entries(tc.obj) != Some(0) || before.table_children(tc.obj) != Some(0) {
                return Err("a table installed with entries in it");
            }
            if before.table_parent(tc.obj).is_some() {
                return Err("a table installed in a second place");
            }
            let top = before.table_of(sc.obj);
            if matches!(op, Op::MapLower(..)) {
                // A level down: in the top table of this space, which
                // counts it.
                let Some(top) = top else {
                    return Err("a lower table in a space with no top table");
                };
                let lower = |s: &State<O, C>| s.table_children(top);
                if after.table_parent(tc.obj) != Some(top)
                    || lower(after) != lower(before).and_then(|n| n.checked_add(1))
                {
                    return Err("a lower table that is not in the top table, or not counted");
                }
            } else if top.is_some()
                || after.table_of(sc.obj) != Some(tc.obj)
                || after.table_parent(tc.obj) != Some(sc.obj)
            {
                return Err("a top table installed over another, or not where it was installed");
            }
        }
        Op::UnmapTable(t) => {
            let Some(tc) = held(before, t) else {
                return Err("a table taken out through nothing");
            };
            if tc.kind != Kind::PageTable || !tc.rights.contains(Rights::WRITE) {
                return Err("a table taken out without the write right on it");
            }
            if before.table_entries(tc.obj) != Some(0) || before.table_children(tc.obj) != Some(0) {
                return Err("a table taken out with entries in it");
            }
            if before.table_parent(tc.obj).is_none() || after.table_parent(tc.obj).is_some() {
                return Err("a table taken out that was not in, or is still in");
            }
        }
        // `store` stands for hardware: its rule looks only at the mapping,
        // not at whether the capability can still be named.
        Op::Store(f) => {
            let Some((m, frame)) = before.recorded_mapping(f) else {
                return Err("a store with no mapping");
            };
            if m.access != Access::Write || before.is_sealed(frame) {
                return Err("a store through a mapping that is not writable, or to a sealed frame");
            }
            // The walk from the space reaches the table that holds the
            // entry: its top table, or one installed in that.
            let top = before.table_of(m.space);
            if top.is_none() || (top != Some(m.table) && before.table_parent(m.table) != top) {
                return Err("a store through a table that is not installed in the space");
            }
            let version = |s: &State<O, C>| s.frame_version(frame);
            if version(after) != version(before).and_then(|v| v.checked_add(1)) {
                return Err("a store that did not change exactly its frame");
            }
        }
        _ => {}
    }
    Ok(())
}

fn env(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[derive(Default, Debug)]
struct Tally {
    states: usize,
    succeeded: [u64; KINDS],
    preempted: u64,
    refused: u64,
    /// States with an executable mapping, a writable one, a sealed frame
    /// that is mapped: the frame rules were exercised, not only reached.
    exec_mapped: u64,
}

impl Tally {
    fn add(&mut self, other: &Tally) {
        self.states += other.states;
        self.preempted += other.preempted;
        self.refused += other.refused;
        self.exec_mapped += other.exec_mapped;
        for (a, b) in self.succeeded.iter_mut().zip(other.succeeded) {
            *a += b;
        }
    }
}

/// From `start`, every sequence of up to `depth` operations from
/// `universe(slots)`. For every state reached:
/// - every invariant holds, and no operation reports an internal error;
/// - a refused operation changed nothing at all;
/// - an operation that went through was one its caller was allowed
///   (`step_rules`);
/// - everything left half done can be finished.
fn explore<const O: usize, const C: usize>(
    name: &str,
    start: State<O, C>,
    slots: &[SlotRef],
    depth: usize,
) -> Tally {
    let ops = universe(slots);
    start.check().unwrap();
    let mut seen: HashSet<State<O, C>> = HashSet::new();
    seen.insert(start.clone());
    let mut frontier = vec![(start, Vec::<Op>::new())];
    let mut tally = Tally::default();
    let mut sizes = Vec::new();
    for _ in 0..depth {
        let mut next = Vec::new();
        for (state, path) in &frontier {
            for op in &ops {
                let mut s = state.clone();
                let r = apply(&mut s, *op);
                let trail = || format!("{name}: {path:?} then {op:?} -> {r:?}");
                assert_ne!(r, Err(Error::Internal), "{}", trail());
                match r {
                    Err(_) => {
                        tally.refused += 1;
                        assert!(
                            s == *state,
                            "a refused operation changed the state: {}",
                            trail()
                        );
                        continue;
                    }
                    Ok(Progress::Preempted) => tally.preempted += 1,
                    Ok(Progress::Done) => tally.succeeded[label(*op)] += 1,
                }
                if let Err(rule) = step_rules(state, *op, &s) {
                    panic!("{rule}: {}", trail());
                }
                if !seen.insert(s.clone()) {
                    continue;
                }
                if let Err(v) = s.check() {
                    panic!("{v:?} after {}", trail());
                }
                if slots
                    .iter()
                    .any(|r| matches!(s.mapping(*r), Ok(Some(m)) if m.access == Access::Exec))
                {
                    tally.exec_mapped += 1;
                }
                // Whatever is half done can be finished from here.
                let mut t = s.clone();
                assert_eq!(t.settle(BIG), Ok(Progress::Done), "{}", trail());
                if let Err(v) = t.check() {
                    panic!("{v:?} after settling {}", trail());
                }
                let mut longer = path.clone();
                longer.push(*op);
                next.push((s, longer));
            }
        }
        sizes.push(next.len());
        frontier = next;
    }
    tally.states = seen.len();
    eprintln!(
        "exhaustive {name}: {} operations, new states per step {sizes:?}, {} states, \
         {} refusals, {} preemptions, {} states with an executable mapping, \
         successes by kind {:?}",
        ops.len(),
        tally.states,
        tally.refused,
        tally.preempted,
        tally.exec_mapped,
        tally.succeeded
    );
    tally
}

/// From boot: six objects (root CNode, boot untyped, the two control
/// objects, two that operations make), six slots per CNode.
#[test]
fn every_short_sequence_from_boot_keeps_every_invariant() {
    type S = State<6, 6>;
    // Every slot of the root CNode, two slots of a CNode made as object 2
    // or 3, and a reference that names no slot.
    let slots = [
        at(0, 0),
        at(0, 1),
        at(0, 2),
        at(0, 3),
        at(0, 4),
        at(0, 5),
        at(2, 0),
        at(2, 1),
        at(3, 0),
        at(3, 1),
        at(5, 9),
    ];
    let depth = env("COLUMEN_EXHAUSTIVE_DEPTH", 3);
    let tally = explore("boot", S::boot_full(14).unwrap(), &slots, depth);
    // The bounds mean nothing unless the enumeration got somewhere.
    if depth >= 3 {
        assert!(tally.preempted > 0);
        assert!(tally.states > 10_000, "only {} states", tally.states);
        // A mapping needs a frame, a space and an installed table: five
        // steps, so the prepared worlds are where mappings happen.
        for kind in [0, 1, 2, 3, 4, 5, 6, 7, 10, 12, 13, 14, 15] {
            assert!(tally.succeeded[kind] > 0, "operation {kind}: {tally:?}");
        }
    }
}

type W = State<9, 10>;

/// The slots aimed at in the prepared worlds (the root CNode has ten
/// slots there, the last two holding the control objects): every slot of
/// the root CNode, two slots of a CNode made as object 2, and a reference that
/// names no slot.
const WORLD_SLOTS: [SlotRef; 13] = [
    at(0, 0),
    at(0, 1),
    at(0, 2),
    at(0, 3),
    at(0, 4),
    at(0, 5),
    at(0, 6),
    at(0, 7),
    at(0, 8),
    at(0, 9),
    at(2, 0),
    at(2, 1),
    at(7, 9),
];

/// Worlds that three steps from boot cannot reach: each is built by a
/// fixed sequence of operations that must all succeed, and is then the
/// start of its own exhaustive enumeration.
fn worlds() -> Vec<(&'static str, W)> {
    let u = W::BOOT_UNTYPED_SLOT;
    let grant = W::exec_grant_slot();
    let control = W::iommu_control_slot();
    let fresh = || W::boot_full(16).unwrap();
    // The page table of a world's address space or DMA domain.
    const TABLE: SlotRef = at(0, 7);
    let table = |s: &mut W, space: SlotRef| {
        s.retype(u, Kind::PageTable, 0, &[TABLE]).unwrap();
        s.map_table(TABLE, space).unwrap();
    };
    let mut out = Vec::new();

    // A frame mapped writable in an address space.
    let mut s = fresh();
    s.retype(u, Kind::Frame, 0, &[at(0, 2)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[at(0, 3)]).unwrap();
    table(&mut s, at(0, 3));
    s.map(at(0, 2), at(0, 3), Access::Write, None).unwrap();
    out.push(("written frame", s.clone()));

    // The same with the table deleted under the mapping, and with the
    // address space deleted over the table.
    let mut t = s.clone();
    assert_eq!(t.delete(TABLE, BIG), Ok(Progress::Done));
    out.push(("mapping under a deleted table", t));
    assert_eq!(s.delete(at(0, 3), BIG), Ok(Progress::Done));
    out.push(("table of a deleted space", s));

    // A sealed frame with a ticket, running in an address space, and a
    // reader's copy of the frame.
    let mut s = fresh();
    s.retype(u, Kind::Frame, 0, &[at(0, 2)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[at(0, 3)]).unwrap();
    table(&mut s, at(0, 3));
    s.seal(at(0, 2)).unwrap();
    s.endorse(at(0, 2), grant, at(0, 4)).unwrap();
    s.map(at(0, 2), at(0, 3), Access::Exec, Some(at(0, 4)))
        .unwrap();
    s.copy(at(0, 2), at(0, 5), Rights::READ).unwrap();
    out.push(("ticketed image", s));

    // Two frames, one sealed with a ticket and one not, and an address
    // space: the ticket must be good for its own frame only (review
    // finding C9-2).
    let mut s = fresh();
    s.retype(u, Kind::Frame, 0, &[at(0, 2)]).unwrap();
    s.retype(u, Kind::Frame, 0, &[at(0, 3)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[at(0, 4)]).unwrap();
    table(&mut s, at(0, 4));
    s.seal(at(0, 2)).unwrap();
    s.endorse(at(0, 2), grant, at(0, 5)).unwrap();
    out.push(("two frames, one ticket", s));

    // Two sealed frames and a ticket for the first.
    let mut s = fresh();
    s.retype(u, Kind::Frame, 0, &[at(0, 2)]).unwrap();
    s.retype(u, Kind::Frame, 0, &[at(0, 3)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[at(0, 4)]).unwrap();
    table(&mut s, at(0, 4));
    s.seal(at(0, 2)).unwrap();
    s.seal(at(0, 3)).unwrap();
    s.endorse(at(0, 2), grant, at(0, 5)).unwrap();
    out.push(("two sealed frames, one ticket", s));

    // A grant bound to an address space, and an unsealed frame running
    // there through it: the JIT case.
    let mut s = fresh();
    s.retype(u, Kind::Frame, 0, &[at(0, 2)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[at(0, 3)]).unwrap();
    table(&mut s, at(0, 3));
    s.bind_grant(grant, at(0, 3), at(0, 4)).unwrap();
    s.map(at(0, 2), at(0, 3), Access::Exec, Some(at(0, 4)))
        .unwrap();
    out.push(("bound grant", s));

    // A table that is out and an address space with none: who may put
    // it in.
    let mut s = fresh();
    s.retype(u, Kind::Frame, 0, &[at(0, 2)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[at(0, 3)]).unwrap();
    s.retype(u, Kind::PageTable, 0, &[TABLE]).unwrap();
    out.push(("a table that is out", s));

    // Two levels: a top table with a lower one in it, a frame mapped
    // through the lower one, and a third table that is out.
    let mut s = fresh();
    s.retype(u, Kind::Frame, 0, &[at(0, 2)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[at(0, 3)]).unwrap();
    table(&mut s, at(0, 3));
    s.retype(u, Kind::PageTable, 0, &[at(0, 4), at(0, 5)])
        .unwrap();
    s.map_lower_table(at(0, 4), at(0, 3)).unwrap();
    let lower = s.cap(at(0, 4)).unwrap().unwrap().obj;
    s.map_at(at(0, 2), at(0, 3), Some(lower), Access::Write, None)
        .unwrap();
    out.push(("two levels of tables", s));

    // Device memory with a frame made from it, an address space and a
    // grant bound to that space: what a driver cell holds.
    let dev = W::device_untyped_slot();
    let mut s = W::boot_with_device(15, 14).unwrap();
    s.retype(dev, Kind::Frame, 0, &[at(0, 2)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[at(0, 3)]).unwrap();
    s.retype(u, Kind::PageTable, 0, &[at(0, 5)]).unwrap();
    s.map_table(at(0, 5), at(0, 3)).unwrap();
    s.bind_grant(grant, at(0, 3), at(0, 4)).unwrap();
    out.push(("device memory", s));

    // A second CNode with capabilities in it, and a revoke of the boot
    // untyped stopped after one step.
    let mut s = fresh();
    s.retype(u, Kind::CNode, 0, &[at(0, 2)]).unwrap();
    s.retype(u, Kind::Frame, 0, &[at(2, 0)]).unwrap();
    s.copy(at(2, 0), at(2, 1), Rights::READ).unwrap();
    s.retype(u, Kind::Endpoint, 0, &[at(0, 3)]).unwrap();
    assert_eq!(s.revoke(u, 1), Ok(Progress::Preempted));
    out.push(("revoke in progress", s));

    // A DMA domain and a frame.
    let mut s = fresh();
    s.make_dma_domain(u, control, at(0, 2)).unwrap();
    s.retype(u, Kind::Frame, 0, &[at(0, 3)]).unwrap();
    table(&mut s, at(0, 2));
    out.push(("dma domain", s));

    out
}

/// The same enumeration from each prepared world, so that every frame
/// operation is exercised in depth and not only reached.
#[test]
fn every_short_sequence_from_prepared_worlds_keeps_every_invariant() {
    let depth = env("COLUMEN_EXHAUSTIVE_WORLD_DEPTH", 2);
    let mut total = Tally::default();
    for (name, world) in worlds() {
        total.add(&explore(name, world, &WORLD_SLOTS, depth));
    }
    if depth >= 2 {
        for (kind, n) in total.succeeded.iter().enumerate() {
            assert!(*n > 0, "operation {kind} never succeeded: {total:?}");
        }
        assert!(total.preempted > 0);
        assert!(total.exec_mapped > 100, "{total:?}");
    }
}
