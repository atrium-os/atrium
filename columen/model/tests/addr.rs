//! Slot addresses: what a capability to a CNode lets its holder do to
//! that CNode (kernel spec §4.2, review finding C16-1).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{Error, Kind, ObjId, Progress, Reach, Rights, SlotAddr, SlotRef, State};

const CN: usize = 8;
type S = State<16, CN>;
const BIG: u32 = 1_000_000;

fn slot(cnode: ObjId, index: u16) -> SlotRef {
    SlotRef { cnode, index }
}
fn root(index: u16) -> SlotRef {
    slot(S::ROOT_CNODE, index)
}
/// A slot of the cell's own root CNode.
fn own(index: u16) -> SlotAddr {
    SlotAddr { via: None, index }
}
/// A slot of the shared CNode, through the cell's capability to it.
fn shared(index: u16) -> SlotAddr {
    SlotAddr {
        via: Some(VIA),
        index,
    }
}
/// The root task's slot for an endpoint made through the shared CNode's
/// memory capability: what a revoke through that capability takes away.
const WITNESS: u16 = 6;
/// Where the cell keeps its capability to the shared CNode.
const VIA: u16 = 1;

/// A cell and a CNode it shares with others.
struct World {
    s: S,
    /// The cell's root CNode. Slot 0: untyped memory of its own. Slot 1:
    /// its capability to the shared CNode, with the rights under test.
    /// Slot 2: an endpoint made from its memory. Slot 3: free.
    cell: ObjId,
    /// The shared CNode. Slot 0: an endpoint. Slot 1: untyped memory, with
    /// the owner's right. Slot 2: an endpoint made from that. Slot 3:
    /// free. The root task keeps a capability to the CNode, the endpoint
    /// and the memory, so nothing the cell deletes here is destroyed.
    shared: ObjId,
}

fn world(rights: Rights) -> World {
    let mut s = S::boot(20).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::CNode, 0, &[root(2), root(3)]).unwrap();
    let cell = s.cap(root(2)).unwrap().unwrap().obj;
    let shared = s.cap(root(3)).unwrap().unwrap().obj;
    s.retype(u, Kind::Endpoint, 0, &[root(4)]).unwrap();
    s.retype(u, Kind::Untyped, 12, &[root(5)]).unwrap();
    s.copy(root(4), slot(shared, 0), Rights::ALL).unwrap();
    s.copy_owner(root(5), slot(shared, 1), Rights::ALL).unwrap();
    s.retype(slot(shared, 1), Kind::Endpoint, 0, &[slot(shared, 2)])
        .unwrap();
    // Something made through the shared memory that lives elsewhere.
    s.retype(slot(shared, 1), Kind::Endpoint, 0, &[root(WITNESS)])
        .unwrap();
    s.retype(u, Kind::Untyped, 12, &[slot(cell, 0)]).unwrap();
    s.retype(slot(cell, 0), Kind::Endpoint, 0, &[slot(cell, 2)])
        .unwrap();
    s.copy_owner(root(3), slot(cell, VIA), rights).unwrap();
    s.check().unwrap();
    World { s, cell, shared }
}

/// The same with a revoke by the root task under way on the shared
/// memory capability.
fn world_revoking(rights: Rights) -> World {
    let mut w = world(rights);
    assert_eq!(w.s.revoke(slot(w.shared, 1), 1), Ok(Progress::Preempted));
    assert_eq!(w.s.is_revoking(slot(w.shared, 1)), Ok(true));
    w.s.check().unwrap();
    w
}

const READ: Rights = Rights::READ;
const WRITE: Rights = Rights::WRITE;
fn both() -> Rights {
    READ.union(WRITE)
}

#[test]
fn each_reach_needs_its_right_on_the_cnode_capability() {
    assert_eq!(Reach::Use.needs(), READ);
    assert_eq!(Reach::Place.needs(), WRITE);
    assert_eq!(Reach::Remove.needs(), WRITE);
    assert_eq!(Reach::Take.needs(), both());
    assert_eq!(Reach::Revoke.needs(), both());
    assert_eq!(Reach::Own.needs(), READ.union(Rights::REVOKE));
    for bits in 0..16 {
        let rights = Rights::from_bits(bits);
        let w = world(rights);
        for reach in [
            Reach::Use,
            Reach::Own,
            Reach::Place,
            Reach::Remove,
            Reach::Revoke,
            Reach::Take,
        ] {
            let got = w.s.resolve(w.cell, shared(0), reach);
            if rights.contains(reach.needs()) {
                assert_eq!(got, Ok(slot(w.shared, 0)), "{rights:?} {reach:?}");
            } else {
                assert_eq!(got, Err(Error::NoRights), "{rights:?} {reach:?}");
            }
            // The cell's own CNode needs no capability.
            assert_eq!(w.s.resolve(w.cell, own(3), reach), Ok(slot(w.cell, 3)));
        }
    }
    // The first lookup must find a capability to a CNode.
    let w = world(Rights::ALL);
    let through = |via| SlotAddr {
        via: Some(via),
        index: 0,
    };
    assert_eq!(
        w.s.resolve(w.cell, through(3), Reach::Use),
        Err(Error::EmptySlot)
    );
    assert_eq!(
        w.s.resolve(w.cell, through(2), Reach::Use),
        Err(Error::WrongKind)
    );
    assert_eq!(
        w.s.resolve(w.cell, through(999), Reach::Use),
        Err(Error::InvalidSlot)
    );
    // An index past the end of the second CNode is refused by the call.
    let mut s = w.s.clone();
    assert_eq!(
        s.copy_at(w.cell, shared(999), own(3), Rights::ALL),
        Err(Error::InvalidSlot)
    );
    assert!(s == w.s);
}

#[test]
fn a_reader_of_a_shared_cnode_uses_what_is_there_and_changes_nothing_in_it() {
    let w = world(READ);
    let mut s = w.s.clone();
    // Copy out, and make objects from the memory found there.
    s.copy_at(w.cell, shared(0), own(3), Rights::ALL).unwrap();
    s.delete_at(w.cell, own(3), BIG).unwrap();
    s.retype_at(w.cell, shared(1), Kind::Endpoint, 0, &[own(3)])
        .unwrap();
    s.check().unwrap();
    // Put nothing in, take nothing away.
    let no = Err(Error::NoRights);
    assert_eq!(s.copy_at(w.cell, own(2), shared(3), Rights::ALL), no);
    assert_eq!(s.copy_owner_at(w.cell, own(2), shared(3), Rights::ALL), no);
    // And no owner's copy comes out: a plain copy never has that right.
    assert_eq!(s.copy_owner_at(w.cell, shared(1), own(4), Rights::ALL), no);
    s.copy_at(w.cell, shared(1), own(4), Rights::ALL).unwrap();
    let got = s.cap(slot(w.cell, 4)).unwrap().unwrap();
    assert!(!got.rights.contains(Rights::REVOKE));
    s.delete_at(w.cell, own(4), BIG).unwrap();
    let before = s.clone();
    assert_eq!(s.mint_at(w.cell, own(2), shared(3), Rights::ALL, 7), no);
    assert_eq!(s.move_at(w.cell, own(2), shared(3)), no);
    assert_eq!(s.move_at(w.cell, shared(0), own(4)), no);
    assert_eq!(
        s.retype_at(w.cell, own(0), Kind::Endpoint, 0, &[own(4), shared(3)]),
        no
    );
    assert_eq!(s.delete_at(w.cell, shared(0), BIG), Err(Error::NoRights));
    assert_eq!(s.revoke_at(w.cell, shared(1), BIG), Err(Error::NoRights));
    assert!(s == before);
}

#[test]
fn a_writer_without_the_read_right_fills_and_empties_but_gets_nothing_out() {
    let w = world(WRITE);
    let mut s = w.s.clone();
    s.copy_at(w.cell, own(2), shared(3), Rights::ALL).unwrap();
    assert_eq!(s.delete_at(w.cell, shared(3), BIG), Ok(Progress::Done));
    // Deleting an entry, yes; revoking through one reaches further than
    // this CNode and is not a writer's to do.
    assert_eq!(s.revoke_at(w.cell, shared(1), BIG), Err(Error::NoRights));
    // Nor is deleting a capability that carries the owner's right, which
    // would take back what was made through it all the same.
    assert_eq!(s.delete_at(w.cell, shared(1), BIG), Err(Error::NoRights));
    assert!(s.cap(slot(w.shared, 2)).unwrap().is_some());
    assert_eq!(s.delete_at(w.cell, shared(0), BIG), Ok(Progress::Done));
    s.check().unwrap();
    let mut s = w.s.clone();
    let no = Err(Error::NoRights);
    assert_eq!(s.copy_at(w.cell, shared(0), own(3), Rights::ALL), no);
    assert_eq!(s.mint_at(w.cell, shared(0), own(3), Rights::ALL, 7), no);
    assert_eq!(s.move_at(w.cell, shared(0), own(3)), no);
    assert_eq!(
        s.retype_at(w.cell, shared(1), Kind::Endpoint, 0, &[own(3)]),
        no
    );
    assert!(s == w.s);
    // With both rights a capability moves out.
    let w = world(both());
    let mut s = w.s.clone();
    s.move_at(w.cell, shared(0), own(3)).unwrap();
    assert_eq!(s.cap(slot(w.shared, 0)), Ok(None));
    // An owner's capability does not move out without the owner's
    // right on the CNode capability; it is deleted, as it is revoked.
    assert_eq!(s.move_at(w.cell, shared(1), own(4)), Err(Error::NoRights));
    assert_eq!(s.revoke_at(w.cell, shared(1), BIG), Ok(Progress::Done));
    assert_eq!(s.cap(slot(w.shared, 2)), Ok(None));
    assert_eq!(s.delete_at(w.cell, shared(1), BIG), Ok(Progress::Done));
    s.check().unwrap();
    let w = world(Rights::ALL);
    let mut s = w.s.clone();
    s.move_at(w.cell, shared(1), own(3)).unwrap();
    s.check().unwrap();
    // The owner of the CNode takes an owner's copy out.
    let w = world(READ.union(Rights::REVOKE));
    let mut s = w.s.clone();
    s.copy_owner_at(w.cell, shared(1), own(3), Rights::ALL)
        .unwrap();
    let got = s.cap(slot(w.cell, 3)).unwrap().unwrap();
    assert!(got.rights.contains(Rights::REVOKE));
    s.check().unwrap();
}

/// One call of the cell.
#[derive(Clone, Copy, Debug)]
enum Call {
    Copy(SlotAddr, SlotAddr),
    CopyOwner(SlotAddr, SlotAddr),
    Mint(SlotAddr, SlotAddr),
    Move(SlotAddr, SlotAddr),
    Delete(SlotAddr),
    Revoke(SlotAddr),
    Retype(SlotAddr, Kind, SlotAddr),
}

fn calls() -> Vec<Call> {
    let mut addrs = Vec::new();
    for index in 0..4 {
        addrs.push(own(index));
        addrs.push(shared(index));
    }
    let mut out = Vec::new();
    for &a in &addrs {
        out.push(Call::Delete(a));
        out.push(Call::Revoke(a));
        for &b in &addrs {
            out.push(Call::Copy(a, b));
            out.push(Call::CopyOwner(a, b));
            out.push(Call::Mint(a, b));
            out.push(Call::Move(a, b));
            out.push(Call::Retype(a, Kind::Endpoint, b));
            out.push(Call::Retype(a, Kind::CNode, b));
        }
    }
    out
}

fn run(s: &mut S, cell: ObjId, call: Call) -> Result<(), Error> {
    match call {
        Call::Copy(a, b) => s.copy_at(cell, a, b, Rights::ALL),
        Call::CopyOwner(a, b) => s.copy_owner_at(cell, a, b, Rights::ALL),
        Call::Mint(a, b) => s.mint_at(cell, a, b, Rights::ALL, 7),
        Call::Move(a, b) => s.move_at(cell, a, b),
        Call::Delete(a) => s.delete_at(cell, a, BIG).map(|_| ()),
        Call::Revoke(a) => s.revoke_at(cell, a, BIG).map(|_| ()),
        Call::Retype(a, kind, b) => s.retype_at(cell, a, kind, 0, &[b]),
    }
}

/// The capabilities in a CNode, slot by slot.
fn contents(s: &S, cnode: ObjId) -> Vec<Option<columen_model::Cap>> {
    (0..CN)
        .map(|i| s.cap(slot(cnode, u16::try_from(i).unwrap())).ok().flatten())
        .collect()
}

/// The rights the cell holds on the shared CNode: those of every
/// capability to it in the cell's root CNode.
fn held(s: &S, w: &World) -> Rights {
    contents(s, w.cell)
        .into_iter()
        .flatten()
        .filter(|c| c.obj == w.shared)
        .fold(Rights::NONE, |r, c| r.union(c.rights))
}

/// The rule itself, stated on what a call changed and not on how the model
/// decides: without the write right nothing in the shared CNode changes,
/// without the read right the cell gets no object out of it, without the
/// owner's right it copies no owner's capability out of it, and without
/// both read and write nothing made from what is there is taken back.
fn check_step(before: &S, after: &S, w: &World) -> Result<(), &'static str> {
    let rights = held(before, w);
    if !rights.contains(WRITE) && contents(before, w.shared) != contents(after, w.shared) {
        return Err("the shared CNode changed without the write right");
    }
    if !rights.contains(READ) {
        let objs = |s: &S, cnode| -> Vec<ObjId> {
            contents(s, cnode)
                .into_iter()
                .flatten()
                .map(|c| c.obj)
                .collect()
        };
        let had = objs(before, w.cell);
        let there = objs(before, w.shared);
        if objs(after, w.cell)
            .iter()
            .any(|o| !had.contains(o) && there.contains(o))
        {
            return Err("the cell got an object out of the shared CNode without the read right");
        }
    }
    let owned = |s: &S, cnode| -> Vec<ObjId> {
        contents(s, cnode)
            .into_iter()
            .flatten()
            .filter(|c| c.rights.contains(Rights::REVOKE))
            .map(|c| c.obj)
            .collect()
    };
    if !rights.contains(Rights::REVOKE) {
        let had = owned(before, w.cell);
        let there = owned(before, w.shared);
        if owned(after, w.cell)
            .iter()
            .any(|o| !had.contains(o) && there.contains(o))
        {
            return Err("an owner's copy came out of the shared CNode without the owner's right");
        }
    }
    // The endpoint the root task made through the shared memory
    // capability stands for everything derived from what is in the
    // shared CNode, whether a revoke or a delete takes it away.
    if !rights.contains(READ.union(WRITE))
        && before.cap(root(WITNESS)).ok().flatten().is_some()
        && after.cap(root(WITNESS)).ok().flatten().is_none()
    {
        return Err("something made through the shared CNode taken back without read and write");
    }
    // A revoke someone has begun on a capability there is theirs to
    // finish or give up.
    let revoking = |s: &S| s.is_revoking(slot(w.shared, 1)).unwrap_or(false);
    if !rights.contains(READ.union(WRITE)) && revoking(before) && !revoking(after) {
        return Err("a revoke in progress ended without read and write");
    }
    Ok(())
}

/// Every sequence of two calls of the cell, for every set of rights on its
/// capability to the shared CNode. Two calls and no more: at three a cell
/// with the write right can put a capability of its own in, give up the
/// write right and then revoke its own capability, which rightly empties
/// the slot again.
#[test]
fn every_two_calls_of_a_cell_respect_the_rights_on_its_cnode_capability() {
    let calls = calls();
    let (mut ran, mut worked, mut changed, mut got) = (0u64, 0u64, 0u64, 0u64);
    let (mut ended, mut worlds) = (0u64, Vec::new());
    for bits in 0..16 {
        worlds.push((bits, world(Rights::from_bits(bits))));
        worlds.push((bits, world_revoking(Rights::from_bits(bits))));
    }
    for (bits, w) in worlds {
        let revoking = |s: &S| s.is_revoking(slot(w.shared, 1)).unwrap_or(false);
        for &first in &calls {
            let mut one = w.s.clone();
            let r = run(&mut one, w.cell, first);
            one.check().unwrap();
            if let Err(e) = check_step(&w.s, &one, &w) {
                panic!("{e}: rights {bits:#06b}, {first:?}");
            }
            if r.is_err() {
                assert!(one == w.s, "a refused call changed something: {first:?}");
                continue;
            }
            for &second in &calls {
                let mut two = one.clone();
                let r = run(&mut two, w.cell, second);
                two.check().unwrap();
                ran += 1;
                if let Err(e) = check_step(&one, &two, &w) {
                    panic!("{e}: rights {bits:#06b}, {first:?} then {second:?}");
                }
                if revoking(&one) && !revoking(&two) {
                    ended += 1;
                }
                if r.is_ok() {
                    worked += 1;
                    if contents(&one, w.shared) != contents(&two, w.shared) {
                        changed += 1;
                    }
                    if contents(&one, w.cell) != contents(&two, w.cell) {
                        got += 1;
                    }
                } else {
                    assert!(two == one, "a refused call changed something: {second:?}");
                }
            }
        }
    }
    // The run is not vacuous.
    assert!(ran > 100_000 && ended > 10, "{ran} {ended}");
    assert!(
        worked > 1000 && changed > 100 && got > 100,
        "{worked} {changed} {got}"
    );
}
