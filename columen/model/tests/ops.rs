//! Each operation of the capability-space model, case by case.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{
    Error, Kind, ObjId, Progress, Rights, SlotRef, State, ENDPOINT_BITS, FRAME_BITS, MAX_DEPTH,
};

type S = State<16, 8>;
const BIG: u32 = 1_000_000;
// The out-of-memory test relies on an endpoint being smaller than a frame.
const _: () = assert!(ENDPOINT_BITS < FRAME_BITS);

fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
fn slot(cnode: ObjId, index: u16) -> SlotRef {
    SlotRef { cnode, index }
}
fn boot() -> S {
    let s = S::boot(20).unwrap();
    s.check().unwrap();
    s
}
/// The result of an operation that is expected to have completed.
trait Outcome: std::fmt::Debug {
    fn completed(&self) -> bool;
}
impl Outcome for Result<Progress, Error> {
    fn completed(&self) -> bool {
        *self == Ok(Progress::Done)
    }
}
impl Outcome for Result<(), Error> {
    fn completed(&self) -> bool {
        self.is_ok()
    }
}
#[track_caller]
fn done(r: impl Outcome) {
    assert!(r.completed(), "{r:?}");
}
fn obj_of(s: &S, r: SlotRef) -> ObjId {
    s.cap(r).unwrap().unwrap().obj
}
/// Call an operation with a budget of one step until it stops being preempted.
fn stepwise(s: &mut S, mut op: impl FnMut(&mut S) -> Result<Progress, Error>) -> Result<(), Error> {
    for _ in 0..10_000 {
        let r = op(s);
        s.check().unwrap();
        match r {
            Ok(Progress::Preempted) => continue,
            Ok(Progress::Done) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    panic!("operation did not finish");
}

#[test]
fn boot_state_is_consistent() {
    let s = boot();
    assert!(s.is_quiescent());
    assert_eq!(
        s.cap(S::ROOT_CNODE_SLOT).unwrap().unwrap().kind,
        Kind::CNode
    );
    assert_eq!(
        s.cap(S::BOOT_UNTYPED_SLOT).unwrap().unwrap().kind,
        Kind::Untyped
    );
    assert_eq!(s.cap(root(2)), Ok(None));
    assert_eq!(s.cap(root(8)), Err(Error::InvalidSlot));
    assert_eq!(State::<1, 8>::boot(20), Err(Error::BadArgument));
    assert_eq!(S::boot(3), Err(Error::BadArgument));
}

#[test]
fn retype_makes_objects_with_full_rights_as_children_of_the_untyped() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2), root(3)]));
    s.check().unwrap();
    let a = s.cap(root(2)).unwrap().unwrap();
    let b = s.cap(root(3)).unwrap().unwrap();
    assert_eq!(
        (a.kind, a.rights, a.badge),
        (Kind::Endpoint, Rights::ALL, 0)
    );
    assert_ne!(a.obj, b.obj);
    assert_eq!(s.parent_of(root(2)), Ok(Some(S::BOOT_UNTYPED_SLOT)));
    assert_eq!(s.parent_of(root(3)), Ok(Some(S::BOOT_UNTYPED_SLOT)));
}

#[test]
fn retype_refuses_bad_requests_and_changes_nothing() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2)]));
    let before = s.clone();
    let u = S::BOOT_UNTYPED_SLOT;
    assert_eq!(
        s.retype(root(2), Kind::Endpoint, 0, &[root(3)]),
        Err(Error::WrongKind)
    );
    assert_eq!(
        s.retype(root(4), Kind::Endpoint, 0, &[root(3)]),
        Err(Error::EmptySlot)
    );
    assert_eq!(
        s.retype(u, Kind::Endpoint, 0, &[root(2)]),
        Err(Error::OccupiedSlot)
    );
    assert_eq!(
        s.retype(u, Kind::Endpoint, 0, &[root(3), root(3)]),
        Err(Error::BadArgument)
    );
    assert_eq!(s.retype(u, Kind::Endpoint, 0, &[]), Err(Error::BadArgument));
    assert_eq!(
        s.retype(u, Kind::Endpoint, 5, &[root(3)]),
        Err(Error::BadArgument)
    );
    assert_eq!(
        s.retype(u, Kind::Untyped, 20, &[root(3)]),
        Err(Error::BadArgument)
    );
    assert_eq!(
        s.retype(u, Kind::Untyped, 3, &[root(3)]),
        Err(Error::BadArgument)
    );
    assert_eq!(
        s.retype(u, Kind::Endpoint, 0, &[root(9)]),
        Err(Error::InvalidSlot)
    );
    assert_eq!(s, before);
}

#[test]
fn retype_runs_out_of_memory_exactly_where_the_headers_begin() {
    // Every object takes a header of 2^6 units from the far end of the
    // same untyped object. 2^13 units hold one frame of 2^12, not two.
    let mut s = S::boot(FRAME_BITS + 1).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    assert_eq!(
        s.retype(u, Kind::Frame, 0, &[root(2), root(3)]),
        Err(Error::NoMemory)
    );
    done(s.retype(u, Kind::Frame, 0, &[root(2)]));
    assert_eq!(
        s.retype(u, Kind::Frame, 0, &[root(3)]),
        Err(Error::NoMemory)
    );
    // The rest serves smaller objects.
    done(s.retype(u, Kind::Endpoint, 0, &[root(3)]));
    s.check().unwrap();
    // 2^10 units: three endpoints of 2^8 with their headers are 960, a
    // fourth would be 1280.
    let mut s = S::boot(FRAME_BITS + 1).unwrap();
    done(s.retype(u, Kind::Untyped, 10, &[root(2)]));
    assert_eq!(
        s.retype(
            root(2),
            Kind::Endpoint,
            0,
            &[root(3), root(4), root(5), root(6)]
        ),
        Err(Error::NoMemory)
    );
    done(s.retype(root(2), Kind::Endpoint, 0, &[root(3), root(4), root(5)]));
    assert_eq!(
        s.retype(root(2), Kind::Endpoint, 0, &[root(6)]),
        Err(Error::NoMemory)
    );
    s.check().unwrap();
    // The headers come back with the rest, when the last child is gone.
    for slot in [3, 4, 5] {
        s.delete(root(slot), BIG).unwrap();
    }
    done(s.retype(root(2), Kind::Endpoint, 0, &[root(3), root(4), root(5)]));
    s.check().unwrap();
}

#[test]
fn an_object_and_its_header_may_fill_an_untyped_exactly() {
    // Found by the random tests: the invariant check once rejected an
    // object that ended where its untyped object ended. With headers,
    // 2^7 units hold an object of 2^6 and its header and nothing more;
    // an object the size of the untyped object never fits.
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Untyped, 7, &[root(2)]));
    done(s.retype(root(2), Kind::Untyped, 6, &[root(3)]));
    s.check().unwrap();
    assert_eq!(
        s.retype(root(2), Kind::Endpoint, 0, &[root(4)]),
        Err(Error::NoMemory)
    );
    done(s.retype(u, Kind::Untyped, FRAME_BITS, &[root(5)]));
    assert_eq!(
        s.retype(root(5), Kind::Frame, 0, &[root(6)]),
        Err(Error::NoMemory)
    );
    s.check().unwrap();
}

#[test]
fn retype_needs_the_write_right_and_the_owners_right() {
    let mut s = boot();
    done(s.copy(S::BOOT_UNTYPED_SLOT, root(2), Rights::READ));
    assert_eq!(
        s.retype(root(2), Kind::Endpoint, 0, &[root(3)]),
        Err(Error::NoRights)
    );
    // And the owner's right: whoever makes objects can take them back.
    done(s.copy(S::BOOT_UNTYPED_SLOT, root(4), Rights::SHARED));
    assert_eq!(
        s.retype(root(4), Kind::Endpoint, 0, &[root(3)]),
        Err(Error::NoRights)
    );
    done(s.copy_owner(
        S::BOOT_UNTYPED_SLOT,
        root(5),
        Rights::WRITE.union(Rights::REVOKE),
    ));
    done(s.retype(root(5), Kind::Endpoint, 0, &[root(3)]));
    s.check().unwrap();
}

/// Review finding C3-1: handing someone a copy never hands them the
/// owner's right by accident, whatever mask the caller wrote.
#[test]
fn a_plain_copy_never_passes_on_the_owners_right() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2)]));
    done(s.copy(root(2), root(3), Rights::ALL));
    assert_eq!(s.cap(root(3)).unwrap().unwrap().rights, Rights::SHARED);
    done(s.copy(root(3), root(4), Rights::ALL));
    // The holder of the plain copy cannot revoke, so it cannot stop the
    // other holders deriving either.
    assert_eq!(s.revoke(root(3), 100), Err(Error::NoRights));
    assert!(s.holds(root(4)));
    // Nor can it make itself an owner: the explicit copy only keeps what
    // the source has.
    done(s.copy_owner(root(3), root(5), Rights::ALL));
    assert_eq!(s.cap(root(5)).unwrap().unwrap().rights, Rights::SHARED);
    done(s.delete(root(4), BIG));
    done(s.delete(root(5), BIG));
    // Untyped memory: a plain copy cannot make objects.
    done(s.copy(S::BOOT_UNTYPED_SLOT, root(4), Rights::ALL));
    assert_eq!(
        s.retype(root(4), Kind::Endpoint, 0, &[root(5)]),
        Err(Error::NoRights)
    );
    // The explicit form does keep it.
    done(s.copy_owner(root(2), root(6), Rights::ALL));
    assert_eq!(s.cap(root(6)).unwrap().unwrap().rights, Rights::ALL);
    s.check().unwrap();
}

/// Review finding C3-2: a revoke is tied to the slot it was started
/// through, so that slot's capability stays where it is until the revoke
/// is over or given up.
#[test]
fn a_capability_in_the_middle_of_a_revoke_cannot_be_moved() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2)]));
    for i in 3..7 {
        done(s.copy(root(2), root(i), Rights::ALL));
    }
    assert_eq!(s.revoke(root(2), 2), Ok(Progress::Preempted));
    assert_eq!(s.is_revoking(root(2)), Ok(true));
    assert_eq!(s.move_cap(root(2), root(7)), Err(Error::RevokeInProgress));
    assert!(s.holds(root(2)));
    assert!(!s.holds(root(7)));
    s.check().unwrap();
    // Given up, it can move again; finished, too.
    done(s.abort_revoke(root(2)));
    done(s.move_cap(root(2), root(7)));
    assert_eq!(s.revoke(root(7), 1), Ok(Progress::Preempted));
    assert_eq!(s.move_cap(root(7), root(2)), Err(Error::RevokeInProgress));
    assert_eq!(s.revoke(root(7), 1000), Ok(Progress::Done));
    done(s.move_cap(root(7), root(2)));
    s.check().unwrap();
}

#[test]
fn copy_only_removes_rights() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Frame, 0, &[root(2)]));
    done(s.copy(root(2), root(3), Rights::READ.union(Rights::WRITE)));
    // Asking for more than the source has does not add anything.
    done(s.copy(root(3), root(4), Rights::ALL));
    done(s.copy(root(4), root(5), Rights::READ));
    s.check().unwrap();
    assert_eq!(
        s.cap(root(3)).unwrap().unwrap().rights,
        Rights::READ.union(Rights::WRITE)
    );
    assert_eq!(
        s.cap(root(4)).unwrap().unwrap().rights,
        Rights::READ.union(Rights::WRITE)
    );
    assert_eq!(s.cap(root(5)).unwrap().unwrap().rights, Rights::READ);
    assert_eq!(obj_of(&s, root(5)), obj_of(&s, root(2)));
    assert_eq!(s.parent_of(root(5)), Ok(Some(root(4))));
    assert_eq!(s.copy(root(6), root(7), Rights::ALL), Err(Error::EmptySlot));
    assert_eq!(
        s.copy(root(2), root(3), Rights::ALL),
        Err(Error::OccupiedSlot)
    );
}

#[test]
fn mint_badges_once_and_only_endpoints_and_notifications() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)]));
    done(s.retype(u, Kind::Frame, 0, &[root(3)]));
    done(s.mint(root(2), root(4), Rights::ALL, 7));
    assert_eq!(s.cap(root(4)).unwrap().unwrap().badge, 7);
    // A copy of a badged capability keeps the badge; it cannot be changed.
    done(s.copy(root(4), root(5), Rights::READ));
    assert_eq!(s.cap(root(5)).unwrap().unwrap().badge, 7);
    assert_eq!(
        s.mint(root(4), root(6), Rights::ALL, 9),
        Err(Error::NotBadgeable)
    );
    assert_eq!(
        s.mint(root(3), root(6), Rights::ALL, 9),
        Err(Error::NotBadgeable)
    );
    assert_eq!(
        s.mint(root(2), root(6), Rights::ALL, 0),
        Err(Error::BadArgument)
    );
    s.check().unwrap();
}

#[test]
fn move_keeps_the_place_in_the_tree() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2)]));
    done(s.copy_owner(root(2), root(3), Rights::ALL));
    done(s.copy_owner(root(3), root(4), Rights::ALL));
    done(s.copy_owner(root(3), root(5), Rights::ALL));
    done(s.move_cap(root(3), root(6)));
    s.check().unwrap();
    assert_eq!(s.cap(root(3)), Ok(None));
    assert_eq!(s.parent_of(root(6)), Ok(Some(root(2))));
    assert_eq!(s.parent_of(root(4)), Ok(Some(root(6))));
    assert_eq!(s.parent_of(root(5)), Ok(Some(root(6))));
    // Revoking through the new slot reaches the same children.
    done(s.revoke(root(6), BIG));
    assert_eq!(s.cap(root(4)), Ok(None));
    assert_eq!(s.cap(root(5)), Ok(None));
    assert!(s.cap(root(6)).unwrap().is_some());
    s.check().unwrap();
}

#[test]
fn delete_hands_children_to_the_parent() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2)]));
    done(s.copy(root(2), root(3), Rights::ALL));
    done(s.copy(root(3), root(4), Rights::READ));
    done(s.copy(root(3), root(5), Rights::READ));
    done(s.delete(root(3), BIG));
    s.check().unwrap();
    assert_eq!(s.parent_of(root(4)), Ok(Some(root(2))));
    assert_eq!(s.parent_of(root(5)), Ok(Some(root(2))));
    // So the grandparent's revoke still reaches them.
    done(s.revoke(root(2), BIG));
    assert_eq!(s.cap(root(4)), Ok(None));
    assert_eq!(s.cap(root(5)), Ok(None));
    // Deleting an empty slot is a successful no-op.
    done(s.delete(root(3), BIG));
}

#[test]
fn deleting_the_last_capability_destroys_the_object_and_returns_memory() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Frame, 0, &[root(2)]));
    done(s.copy(root(2), root(3), Rights::READ));
    let frame = obj_of(&s, root(2));
    done(s.delete(root(2), BIG));
    assert_eq!(
        s.object_kind(frame),
        Some(Kind::Frame),
        "a copy still names it"
    );
    done(s.delete(root(3), BIG));
    assert_eq!(s.object_kind(frame), None);
    s.check().unwrap();
    // With nothing left in it the untyped starts again from the beginning:
    // a 2^20 untyped holds 256 frames; make 8 at a time, twice from empty.
    let all: [SlotRef; 6] = [root(2), root(3), root(4), root(5), root(6), root(7)];
    done(s.retype(u, Kind::Frame, 0, &all));
    done(s.revoke(u, BIG));
    done(s.retype(u, Kind::Frame, 0, &all));
    s.check().unwrap();
}

#[test]
fn destroying_a_cnode_removes_what_it_holds() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::CNode, 0, &[root(2)]));
    let n = obj_of(&s, root(2));
    // The only capability to an endpoint lives inside the new CNode.
    done(s.retype(u, Kind::Endpoint, 0, &[slot(n, 0)]));
    let ep = obj_of(&s, slot(n, 0));
    // A second CNode is reachable only from inside the first.
    done(s.retype(u, Kind::CNode, 0, &[slot(n, 1)]));
    let inner = obj_of(&s, slot(n, 1));
    done(s.retype(u, Kind::Frame, 0, &[slot(inner, 3)]));
    let frame = obj_of(&s, slot(inner, 3));
    s.check().unwrap();

    done(s.delete(root(2), BIG));
    s.check().unwrap();
    for gone in [n, ep, inner, frame] {
        assert_eq!(s.object_kind(gone), None);
    }
    assert_eq!(s.cap(slot(n, 0)), Err(Error::InvalidSlot));
    // Everything made from the untyped is gone, so it is empty again.
    done(s.retype(u, Kind::Untyped, 19, &[root(2)]));
    done(s.retype(u, Kind::Untyped, 18, &[root(3)]));
}

#[test]
fn revoking_an_untyped_destroys_everything_made_from_it() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Untyped, 16, &[root(2)]));
    done(s.retype(root(2), Kind::Endpoint, 0, &[root(3), root(4)]));
    done(s.mint(root(3), root(5), Rights::ALL, 1));
    done(s.copy(root(5), root(6), Rights::READ));
    let objs = [
        obj_of(&s, root(2)),
        obj_of(&s, root(3)),
        obj_of(&s, root(4)),
    ];
    done(s.revoke(u, BIG));
    s.check().unwrap();
    for i in 2..7 {
        assert_eq!(s.cap(root(i)), Ok(None));
    }
    for o in objs {
        assert_eq!(s.object_kind(o), None);
    }
    assert!(
        s.cap(u).unwrap().is_some(),
        "the revoked capability itself stays"
    );
    assert!(!s.is_revoking(u).unwrap());
    assert_eq!(s.revoke(root(2), BIG), Err(Error::EmptySlot));
}

#[test]
fn deleting_an_untyped_capability_deletes_what_was_made_through_it() {
    // Otherwise the endpoint would pass to the outer untyped capability,
    // where a revoke of the inner untyped object would miss it.
    for budget in [1, BIG] {
        let mut s = boot();
        let u = S::BOOT_UNTYPED_SLOT;
        done(s.retype(u, Kind::Untyped, 16, &[root(2)]));
        done(s.retype(root(2), Kind::Endpoint, 0, &[root(3)]));
        done(s.copy(root(3), root(4), Rights::READ));
        let (inner, ep) = (obj_of(&s, root(2)), obj_of(&s, root(3)));
        stepwise(&mut s, |s| s.delete(root(2), budget)).unwrap();
        assert_eq!(s.cap(root(3)), Ok(None));
        assert_eq!(s.cap(root(4)), Ok(None));
        assert_eq!(s.object_kind(ep), None);
        assert_eq!(s.object_kind(inner), None);
        // The outer untyped is empty again.
        done(s.retype(u, Kind::Untyped, 19, &[root(2)]));
        done(s.retype(u, Kind::Untyped, 18, &[root(3)]));
    }
}

#[test]
fn deleting_a_copy_of_an_untyped_capability_takes_only_what_went_through_it() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Untyped, 16, &[root(2)]));
    done(s.copy_owner(root(2), root(3), Rights::ALL));
    done(s.retype(root(2), Kind::Endpoint, 0, &[root(4)]));
    done(s.retype(root(3), Kind::Endpoint, 0, &[root(5)]));
    done(s.delete(root(3), BIG));
    s.check().unwrap();
    assert!(
        s.cap(root(4)).unwrap().is_some(),
        "made through the original"
    );
    assert_eq!(s.cap(root(5)), Ok(None), "made through the copy");
    assert!(s.cap(root(2)).unwrap().is_some());
}

/// Review finding C1-4, kept as a test so the rule stays visible: a revoke
/// reclaims what was made through the revoked capability and its copies,
/// not what was made through a sibling copy. To reclaim an untyped object
/// for certain, revoke the capability the copies were made from.
#[test]
fn revoking_one_copy_of_an_untyped_capability_leaves_its_siblings_objects() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Untyped, 16, &[root(2)]));
    done(s.copy_owner(root(2), root(3), Rights::ALL));
    done(s.copy_owner(root(2), root(4), Rights::ALL));
    done(s.retype(root(3), Kind::Endpoint, 0, &[root(5)]));
    done(s.revoke(root(4), BIG));
    assert!(s.cap(root(5)).unwrap().is_some());
    done(s.revoke(root(2), BIG));
    assert_eq!(s.cap(root(5)), Ok(None));
    assert_eq!(s.cap(root(3)), Ok(None));
    s.check().unwrap();
}

#[test]
fn revoke_needs_the_revoke_right() {
    // A revoke stops every holder deriving from the object while it runs,
    // so a client handed a capability without the right cannot do that to
    // the server.
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)]));
    let most = Rights::READ.union(Rights::WRITE).union(Rights::GRANT);
    done(s.mint(root(2), root(3), most, 7));
    done(s.copy(root(3), root(4), Rights::READ));
    let before = s.clone();
    assert_eq!(s.revoke(root(3), BIG), Err(Error::NoRights));
    assert_eq!(s, before);
    // The holder can still delete its own capability; its copy passes up.
    done(s.delete(root(3), BIG));
    assert_eq!(s.parent_of(root(4)), Ok(Some(root(2))));
    done(s.mint(root(2), root(5), Rights::ALL, 8));
    s.check().unwrap();
}

/// Review finding C1-1. A revoke used to be outrun by a cell that kept
/// making objects from a descendant untyped. Now nothing can be derived
/// from the object under revoke, or from anything made from its memory,
/// until the revoke ends, so the work only shrinks.
#[test]
fn a_revoke_cannot_be_outrun_by_the_cell_being_reclaimed() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::CNode, 0, &[root(2)]));
    let cell = obj_of(&s, root(2));
    // The cell's allowance, and things it made from it.
    done(s.retype(u, Kind::Untyped, 16, &[slot(cell, 0)]));
    done(s.retype(
        slot(cell, 0),
        Kind::Endpoint,
        0,
        &[slot(cell, 1), slot(cell, 2)],
    ));
    done(s.copy(slot(cell, 1), slot(cell, 3), Rights::ALL));

    let mut rounds = 0;
    let mut refused = 0;
    loop {
        rounds += 1;
        assert!(rounds < 50, "the revoke is being outrun");
        let r = s.revoke(u, 1);
        s.check().unwrap();
        if r == Ok(Progress::Done) {
            break;
        }
        assert_eq!(r, Ok(Progress::Preempted));
        // The cell tries everything that would add work for the revoker.
        for attempt in [
            s.retype(slot(cell, 0), Kind::Endpoint, 0, &[slot(cell, 4)]),
            s.copy(slot(cell, 0), slot(cell, 4), Rights::ALL),
            s.copy(slot(cell, 1), slot(cell, 4), Rights::ALL),
            s.mint(slot(cell, 2), slot(cell, 4), Rights::ALL, 3),
            s.copy(slot(cell, 3), slot(cell, 4), Rights::READ),
            s.retype(u, Kind::Frame, 0, &[slot(cell, 4)]),
        ] {
            match attempt {
                Err(Error::RevokeInProgress) => refused += 1,
                // What it tried to use was already gone.
                Err(Error::EmptySlot | Error::InvalidSlot) => {}
                other => panic!("the cell derived during a revoke: {other:?}"),
            }
        }
        // Nor can it shuffle things inside a CNode that is going.
        let moved = s.move_cap(slot(cell, 3), slot(cell, 5));
        assert!(
            matches!(
                moved,
                Err(Error::RevokeInProgress | Error::EmptySlot | Error::InvalidSlot)
            ),
            "{moved:?}"
        );
        s.check().unwrap();
    }
    assert!(refused > 0);
    // Everything made from the boot untyped is gone, the cell's CNode too.
    assert_eq!(s.object_kind(cell), None);
    assert!(s.is_quiescent());
    done(s.retype(u, Kind::Untyped, 19, &[root(2)]));
    done(s.retype(u, Kind::Untyped, 18, &[root(3)]));
}

/// Review finding C1-2. Destroying a CNode used to be queued for whoever
/// called the kernel next. Now the capability stays in the deleter's slot
/// as a zombie, the deleter does the work, and nobody else pays anything:
/// the other operations take no budget at all.
#[test]
fn an_unfinished_delete_costs_nobody_else() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)]));
    done(s.retype(u, Kind::CNode, 0, &[root(3)]));
    let n = obj_of(&s, root(3));
    done(s.copy(root(2), slot(n, 5), Rights::READ));
    // The deleter does one step and walks away.
    assert_eq!(s.delete(root(3), 1), Ok(Progress::Preempted));
    s.check().unwrap();
    assert!(!s.is_quiescent());
    assert_eq!(s.is_zombie(root(3)), Ok(true));
    // The dying CNode can no longer be used through the zombie or directly.
    assert_eq!(s.cap(root(3)), Ok(None));
    assert_eq!(s.copy(root(3), root(4), Rights::ALL), Err(Error::EmptySlot));
    assert_eq!(s.move_cap(root(3), root(4)), Err(Error::EmptySlot));
    assert_eq!(s.revoke(root(3), BIG), Err(Error::EmptySlot));
    assert_eq!(s.cap(slot(n, 5)), Err(Error::InvalidSlot));
    assert_eq!(
        s.copy(root(2), slot(n, 0), Rights::ALL),
        Err(Error::InvalidSlot)
    );
    // The slot is still occupied: the deleter cannot reuse it for free.
    assert_eq!(
        s.copy(root(2), root(3), Rights::ALL),
        Err(Error::OccupiedSlot)
    );
    // Everyone else carries on, each call complete in itself.
    done(s.copy(root(2), root(4), Rights::ALL));
    done(s.retype(u, Kind::Frame, 0, &[root(5)]));
    done(s.move_cap(root(4), root(6)));
    done(s.delete(root(6), 1));
    done(s.delete(root(5), 1));
    // None of that advanced the destruction.
    assert_eq!(s.is_zombie(root(3)), Ok(true));
    assert!(s.holds(slot(n, 5)));
    s.check().unwrap();
    // The deleter finishes its own work.
    stepwise(&mut s, |s| s.delete(root(3), 1)).unwrap();
    assert_eq!(s.object_kind(n), None);
    assert_eq!(s.cap(root(3)), Ok(None));
    assert!(s.is_quiescent());
}

#[test]
fn whoever_revokes_above_an_unfinished_delete_finishes_it() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::CNode, 0, &[root(3)]));
    let n = obj_of(&s, root(3));
    done(s.retype(u, Kind::Endpoint, 0, &[slot(n, 2)]));
    assert_eq!(s.delete(root(3), 1), Ok(Progress::Preempted));
    stepwise(&mut s, |s| s.revoke(u, 1)).unwrap();
    assert!(s.is_quiescent());
    assert_eq!(s.object_kind(n), None);
    done(s.retype(u, Kind::Untyped, 19, &[root(2)]));
    done(s.retype(u, Kind::Untyped, 18, &[root(3)]));
}

/// CNodes that hold each other's last capability. Destroying one destroys
/// the other, and the first one's own zombie sits inside the second, which
/// therefore has to stay until the very end.
#[test]
fn cnodes_that_hold_each_other_are_destroyed_together() {
    for budget in [1, 2, 5, BIG] {
        let mut s = boot();
        let u = S::BOOT_UNTYPED_SLOT;
        done(s.retype(u, Kind::CNode, 0, &[root(2), root(3)]));
        let (a, b) = (obj_of(&s, root(2)), obj_of(&s, root(3)));
        done(s.retype(u, Kind::Endpoint, 0, &[slot(a, 4), slot(b, 6)]));
        // B's only capability goes into A, A's only one into B.
        done(s.move_cap(root(3), slot(a, 1)));
        done(s.move_cap(root(2), slot(b, 3)));
        s.check().unwrap();
        stepwise(&mut s, |s| s.delete(slot(b, 3), budget)).unwrap();
        assert_eq!(s.object_kind(a), None, "budget {budget}");
        assert_eq!(s.object_kind(b), None, "budget {budget}");
        assert!(s.is_quiescent());
        done(s.retype(u, Kind::Untyped, 19, &[root(2)]));
        done(s.retype(u, Kind::Untyped, 18, &[root(3)]));
    }
}

/// Two unfinished destructions, one found inside the other: the outer one
/// takes the inner one over.
#[test]
fn a_destruction_takes_over_one_it_finds_inside() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::CNode, 0, &[root(2)]));
    let outer = obj_of(&s, root(2));
    done(s.retype(u, Kind::CNode, 0, &[slot(outer, 6)]));
    let inner = obj_of(&s, slot(outer, 6));
    done(s.retype(u, Kind::Frame, 0, &[slot(inner, 7)]));
    assert_eq!(s.delete(slot(outer, 6), 2), Ok(Progress::Preempted));
    assert_eq!(s.is_zombie(slot(outer, 6)), Ok(true));
    stepwise(&mut s, |s| s.delete(root(2), 1)).unwrap();
    assert_eq!(s.object_kind(outer), None);
    assert_eq!(s.object_kind(inner), None);
    assert!(s.is_quiescent());
    done(s.retype(u, Kind::Untyped, 19, &[root(2)]));
    done(s.retype(u, Kind::Untyped, 18, &[root(3)]));
}

/// Handing children to the parent is one step however many there are, so
/// a cell cannot make someone else's delete slow by making copies.
#[test]
fn deleting_a_capability_with_many_copies_takes_one_step() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2)]));
    done(s.copy(root(2), root(3), Rights::ALL));
    for i in 4..8 {
        done(s.copy(root(3), root(i), Rights::READ));
    }
    done(s.delete(root(3), 1));
    s.check().unwrap();
    for i in 4..8 {
        assert_eq!(s.parent_of(root(i)), Ok(Some(root(2))));
    }
}

#[test]
fn every_operation_finishes_one_step_at_a_time() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)]));
    for i in 3..8 {
        done(s.copy(root(2), root(i), Rights::ALL));
    }
    // A delete with five children, preempted after every step.
    stepwise(&mut s, |s| s.delete(root(2), 1)).unwrap();
    for i in 3..8 {
        assert!(
            s.cap(root(i)).unwrap().is_some(),
            "children survive a plain delete"
        );
    }
    // Revoking the untyped, preempted after every step.
    stepwise(&mut s, |s| s.revoke(u, 1)).unwrap();
    for i in 2..8 {
        assert_eq!(s.cap(root(i)), Ok(None));
    }
    assert!(s.is_quiescent());
    // With nothing pending, no budget is needed to settle.
    assert_eq!(s.settle(0), Ok(Progress::Done));
    // With no budget, an operation that has work to do reports it and does nothing.
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)]));
    done(s.copy(root(2), root(3), Rights::ALL));
    done(s.copy(root(2), root(4), Rights::ALL));
    let before = s.clone();
    assert_eq!(s.revoke(root(2), 0), Ok(Progress::Preempted));
    assert_eq!(s, before, "not even a mark: stopping others is never free");
    // One step removes one copy; the mark is up until the revoke ends.
    assert_eq!(s.revoke(root(2), 1), Ok(Progress::Preempted));
    assert!(s.is_revoking(root(2)).unwrap());
    assert!(s.cap(root(3)).unwrap().is_some());
    assert_eq!(s.cap(root(4)), Ok(None));
    done(s.revoke(root(2), BIG));
    assert!(!s.is_revoking(root(2)).unwrap());
    // Revoking where there is nothing to revoke is done at once, unmarked.
    done(s.revoke(root(2), 0));
}

#[test]
fn nothing_can_be_derived_from_a_capability_being_revoked() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2), root(3), root(4)]));
    assert_eq!(s.revoke(u, 1), Ok(Progress::Preempted));
    s.check().unwrap();
    assert!(s.is_revoking(u).unwrap());
    assert_eq!(
        s.copy(u, root(5), Rights::ALL),
        Err(Error::RevokeInProgress)
    );
    assert_eq!(
        s.retype(u, Kind::Frame, 0, &[root(5)]),
        Err(Error::RevokeInProgress)
    );
    done(s.revoke(u, BIG));
    assert!(!s.is_revoking(u).unwrap());
    done(s.retype(u, Kind::Frame, 0, &[root(5)]));
}

/// The case that decides how revoke must work. The capability being revoked
/// sits in a CNode whose only capability is one of its own descendants, so
/// the revoke destroys the CNode, and with it the slot being revoked, while
/// descendants remain. They must still be deleted, not handed to the parent.
#[test]
fn a_revoke_completes_even_if_it_destroys_its_own_slot() {
    for budget in [1, 2, 3, BIG] {
        let mut s = boot();
        let u = S::BOOT_UNTYPED_SLOT;
        done(s.retype(u, Kind::CNode, 0, &[root(2)]));
        let a = obj_of(&s, root(2));
        // X: a copy of the untyped capability, first placed in CNode A.
        done(s.copy_owner(u, slot(a, 0), Rights::ALL));
        // Through X: an endpoint with a copy, then CNode B.
        done(s.retype(slot(a, 0), Kind::Endpoint, 0, &[root(4)]));
        done(s.copy_owner(root(4), root(5), Rights::READ));
        done(s.retype(slot(a, 0), Kind::CNode, 0, &[root(3)]));
        let b = obj_of(&s, root(3));
        let ep = obj_of(&s, root(4));
        // Move X into B. B's only capability, root(3), is X's first child.
        done(s.move_cap(slot(a, 0), slot(b, 0)));
        s.check().unwrap();
        let x = slot(b, 0);

        let mut last = Ok(Progress::Preempted);
        for _ in 0..10_000 {
            last = s.revoke(x, budget);
            s.check().unwrap();
            if last != Ok(Progress::Preempted) {
                break;
            }
        }
        // Either the revoke reports completion, or, restarted after its slot
        // was destroyed, it finds the slot gone. Both mean it finished.
        assert!(
            matches!(last, Ok(Progress::Done) | Err(Error::InvalidSlot)),
            "{last:?}"
        );
        done(s.settle(BIG));
        assert_eq!(s.cap(root(3)), Ok(None), "budget {budget}");
        assert_eq!(s.cap(root(4)), Ok(None), "budget {budget}");
        assert_eq!(s.cap(root(5)), Ok(None), "budget {budget}");
        assert_eq!(s.object_kind(b), None);
        assert_eq!(s.object_kind(ep), None);
        assert_eq!(
            s.object_kind(a),
            Some(Kind::CNode),
            "A was not derived from X"
        );
        s.check().unwrap();
    }
}

#[test]
fn deleting_a_capability_ends_its_revoke_and_passes_the_rest_up() {
    // Only untyped capabilities take their descendants with them. If
    // removing a marked capability finished its revoke instead, a cell
    // could mark a capability with a million copies beneath it, hand it to
    // a victim, and make the victim's delete pay for all of them.
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)]));
    for i in 3..7 {
        done(s.copy(root(2), root(i), Rights::ALL));
    }
    assert_eq!(s.revoke(root(2), 2), Ok(Progress::Preempted));
    assert!(s.is_revoking(root(2)).unwrap());
    done(s.delete(root(2), 1));
    s.check().unwrap();
    let left: Vec<u16> = (3..7)
        .filter(|i| s.cap(root(*i)).unwrap().is_some())
        .collect();
    assert_eq!(left.len(), 2, "the revoke had removed two");
    for i in left {
        assert_eq!(s.parent_of(root(i)), Ok(Some(u)));
        assert_eq!(s.is_blocked(root(i)), Ok(false));
    }
}

#[test]
fn deleting_the_root_cnodes_own_capability_destroys_everything() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::CNode, 0, &[root(2)]));
    let n = obj_of(&s, root(2));
    done(s.retype(u, Kind::Endpoint, 0, &[slot(n, 0), root(3)]));
    stepwise(&mut s, |s| s.delete(S::ROOT_CNODE_SLOT, 1)).unwrap_or(());
    done(s.settle(BIG));
    s.check().unwrap();
    for i in 0..16 {
        assert_eq!(s.object_kind(ObjId(i)), None);
    }
}

#[test]
fn an_unfinished_revoke_lower_down_does_not_stop_one_from_above() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Untyped, 16, &[root(2)]));
    done(s.copy_owner(root(2), root(3), Rights::ALL));
    done(s.retype(root(3), Kind::Endpoint, 0, &[root(4)]));
    done(s.copy_owner(root(4), root(5), Rights::ALL));
    done(s.copy_owner(root(5), root(6), Rights::ALL));
    done(s.copy_owner(root(4), root(7), Rights::ALL));
    // The holder of the copy starts a revoke and does not come back.
    assert_eq!(s.revoke(root(3), 1), Ok(Progress::Preempted));
    assert_eq!(s.cap(root(7)), Ok(None), "one leaf went");
    assert_eq!(s.is_blocked(root(2)), Ok(true));
    // A revoke further down still runs, and so does the owner's.
    done(s.revoke(root(5), BIG));
    assert_eq!(s.cap(root(6)), Ok(None));
    stepwise(&mut s, |s| s.revoke(root(2), 1)).unwrap();
    for i in 3..8 {
        assert_eq!(s.cap(root(i)), Ok(None));
    }
    assert_eq!(s.is_blocked(root(2)), Ok(false));
    done(s.retype(root(2), Kind::Endpoint, 0, &[root(4)]));
    s.check().unwrap();
}

/// Review finding C2-1. A revoke removes leaves first and moves nothing. So
/// at every point where it may stop, each capability that is left hangs
/// under the same capability as before, and a holder further down can
/// still revoke exactly what it delegated.
#[test]
fn a_revoke_that_stops_early_leaves_the_rest_where_it_was() {
    for steps in 0..8 {
        let mut s = boot();
        let u = S::BOOT_UNTYPED_SLOT;
        done(s.retype(u, Kind::Endpoint, 0, &[root(2)]));
        // A in slot 2; T copied from A; D and E copied from T; F from D.
        done(s.copy_owner(root(2), root(3), Rights::ALL));
        done(s.copy_owner(root(3), root(4), Rights::ALL));
        done(s.copy_owner(root(3), root(5), Rights::ALL));
        done(s.copy_owner(root(4), root(6), Rights::ALL));
        done(s.copy_owner(root(2), root(7), Rights::ALL));
        let parents: Vec<_> = (3..8).map(|i| s.parent_of(root(i)).unwrap()).collect();
        // A's holder revokes, gets so far, and its thread is suspended.
        let r = s.revoke(root(2), steps);
        s.check().unwrap();
        if r == Ok(Progress::Preempted) && s.is_revoking(root(2)) == Ok(true) {
            assert_eq!(s.is_blocked(root(3)), Ok(true));
            done(s.abort_revoke(root(2)));
        }
        s.check().unwrap();
        assert_eq!(s.is_blocked(root(2)), Ok(false), "after {steps} steps");
        for (i, before) in (3..8).zip(&parents) {
            if s.cap(root(i)).unwrap().is_some() {
                assert_eq!(
                    s.parent_of(root(i)),
                    Ok(*before),
                    "slot {i} after {steps} steps"
                );
                let above = before.unwrap();
                assert!(
                    s.cap(above).unwrap().is_some(),
                    "slot {i} outlived {above:?}"
                );
            }
        }
        // T's holder revokes: nothing derived from T is left anywhere.
        if s.cap(root(3)).unwrap().is_some() {
            done(s.revoke(root(3), BIG));
            for i in 4..7 {
                assert_eq!(s.cap(root(i)), Ok(None), "slot {i} after {steps} steps");
            }
        } else {
            for i in 4..7 {
                assert_eq!(s.cap(root(i)), Ok(None), "T went before what it lent");
            }
        }
    }
}

/// Review finding C2-2. Stopping the other holders of an object takes the
/// owner's right, costs at least one step, and ends when the revoking
/// thread is stopped.
#[test]
fn a_client_cannot_stop_the_server_minting() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)]));
    // The server asks for every right; a minted capability still comes
    // without the owner's.
    done(s.mint(root(2), root(3), Rights::ALL, 7));
    assert_eq!(s.cap(root(3)).unwrap().unwrap().rights, Rights::SHARED);
    done(s.copy(root(3), root(4), Rights::ALL));
    assert_eq!(s.revoke(root(3), BIG), Err(Error::NoRights));
    assert_eq!(s.delete(root(3), 0), Ok(Progress::Preempted));
    done(s.mint(root(2), root(5), Rights::ALL, 8));
    done(s.delete(root(3), 1));
    done(s.mint(root(2), root(6), Rights::ALL, 9));
    s.check().unwrap();
}

#[test]
fn an_untyped_capability_without_the_owners_right_cannot_stop_anyone() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Untyped, 16, &[root(2)]));
    // Two parties get copies with everything but the owner's right.
    done(s.copy(root(2), root(3), Rights::SHARED));
    done(s.copy(root(2), root(4), Rights::SHARED));
    // They cannot make objects, so nothing can ever hang beneath them
    // that a delete would have to take along.
    assert_eq!(
        s.retype(root(3), Kind::Endpoint, 0, &[root(5)]),
        Err(Error::NoRights)
    );
    assert_eq!(s.revoke(root(3), BIG), Err(Error::NoRights));
    done(s.copy(root(3), root(5), Rights::ALL));
    done(s.delete(root(3), 1));
    assert_eq!(s.parent_of(root(5)), Ok(Some(root(2))));
    assert_eq!(s.is_blocked(root(4)), Ok(false));
    done(s.retype(root(2), Kind::Endpoint, 0, &[root(3)]));
    done(s.copy(root(4), root(6), Rights::ALL));
    s.check().unwrap();
}

#[test]
fn a_stopped_revoke_is_given_up_and_the_others_carry_on() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)]));
    // Two owners of one endpoint, and some copies under the second.
    done(s.copy_owner(root(2), root(3), Rights::ALL));
    done(s.copy_owner(root(3), root(4), Rights::READ));
    done(s.copy_owner(root(3), root(5), Rights::READ));
    assert_eq!(s.revoke(root(3), 1), Ok(Progress::Preempted));
    assert_eq!(
        s.copy_owner(root(2), root(6), Rights::ALL),
        Err(Error::RevokeInProgress)
    );
    // Its thread is suspended: the kernel gives the revoke up.
    done(s.abort_revoke(root(3)));
    done(s.copy_owner(root(2), root(6), Rights::ALL));
    assert!(s.cap(root(4)).unwrap().is_some());
    assert_eq!(s.parent_of(root(4)), Ok(Some(root(3))));
    // Giving up where nothing is in progress is harmless.
    done(s.abort_revoke(root(3)));
    assert_eq!(s.abort_revoke(root(7)), Err(Error::EmptySlot));
    s.check().unwrap();
}

/// Review finding C2-3. While a revoke runs, nothing can be put into a
/// CNode it is going to destroy.
#[test]
fn nothing_is_put_into_a_cnode_under_revoke() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    // Two allowances; a CNode and two endpoints made from the first.
    done(s.retype(u, Kind::Untyped, 16, &[root(2), root(3)]));
    done(s.retype(root(2), Kind::CNode, 0, &[root(4)]));
    let n = obj_of(&s, root(4));
    done(s.retype(root(2), Kind::Endpoint, 0, &[root(5), root(6)]));
    assert_eq!(s.revoke(root(2), 1), Ok(Progress::Preempted));
    assert!(
        s.cap(root(4)).unwrap().is_some(),
        "the CNode is not gone yet"
    );
    // The cell tries to tie its other allowance to the doomed CNode.
    assert_eq!(
        s.move_cap(root(3), slot(n, 0)),
        Err(Error::RevokeInProgress)
    );
    assert_eq!(
        s.copy(root(3), slot(n, 0), Rights::ALL),
        Err(Error::RevokeInProgress)
    );
    assert_eq!(
        s.retype(root(3), Kind::Frame, 0, &[slot(n, 0)]),
        Err(Error::RevokeInProgress)
    );
    // Its other allowance is its own business and still works elsewhere.
    done(s.retype(root(3), Kind::Frame, 0, &[root(7)]));
    done(s.revoke(root(2), BIG));
    assert!(s.cap(root(3)).unwrap().is_some());
    assert!(s.cap(root(7)).unwrap().is_some());
    s.check().unwrap();
}

#[test]
fn a_chain_of_derivations_has_a_limit() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2)]));
    // Copy, delete the source, copy again: the tree never gets deeper,
    // but every derivation counts, so that the bound is cheap to keep.
    let (mut from, mut to) = (root(2), root(3));
    let mut made = 0u16;
    loop {
        match s.copy(from, to, Rights::ALL) {
            Ok(()) => made += 1,
            Err(e) => {
                assert_eq!(e, Error::TooDeep);
                break;
            }
        }
        done(s.delete(from, 1));
        s.check().unwrap();
        std::mem::swap(&mut from, &mut to);
        assert!(made <= MAX_DEPTH, "no limit");
    }
    // The endpoint capability itself is one step below the untyped.
    assert_eq!(made, MAX_DEPTH - 1);
    // Moving does not count, and the capability is as good as ever.
    done(s.move_cap(from, to));
    done(s.move_cap(to, from));
    assert_eq!(s.mint(from, to, Rights::ALL, 3), Err(Error::TooDeep));
    s.check().unwrap();
}

/// The destruction of a CNode is abandoned at every possible point, after
/// the revoke that began it has lost its own slot. A revoke higher up must
/// still find the zombie and finish the work: an unfinished destruction
/// never drops out of the tree.
#[test]
fn an_abandoned_destruction_is_still_reclaimed_from_above() {
    let mut pending_seen = 0;
    for steps in 0..40 {
        let mut s = boot();
        let u = S::BOOT_UNTYPED_SLOT;
        done(s.retype(u, Kind::Untyped, 18, &[root(2)]));
        let allowance = root(2);
        done(s.retype(allowance, Kind::CNode, 0, &[root(6)]));
        let a = obj_of(&s, root(6));
        done(s.copy_owner(allowance, slot(a, 0), Rights::ALL));
        done(s.retype(slot(a, 0), Kind::Endpoint, 0, &[root(4)]));
        done(s.copy_owner(root(4), root(5), Rights::READ));
        done(s.retype(slot(a, 0), Kind::CNode, 0, &[root(3)]));
        let b = obj_of(&s, root(3));
        done(s.move_cap(slot(a, 0), slot(b, 0)));
        let x = slot(b, 0);
        // The revoke of X destroys B, the CNode X lives in.
        assert_eq!(s.revoke(x, 2), Ok(Progress::Preempted));
        assert_eq!(s.revoke(x, 1), Err(Error::InvalidSlot));
        // B's deleter does some of the work and gives up.
        let r = s.delete(root(3), steps);
        s.check().unwrap();
        if r == Ok(Progress::Preempted) {
            pending_seen += 1;
        }
        // The owner of the allowance reclaims it.
        stepwise(&mut s, |s| s.revoke(allowance, 3)).unwrap();
        assert!(s.is_quiescent(), "abandoned after {steps} steps");
        assert_eq!(s.object_kind(b), None, "abandoned after {steps} steps");
        assert_eq!(s.object_kind(a), None);
        assert_eq!(s.cap(root(4)), Ok(None));
        // The allowance is whole again.
        done(s.retype(allowance, Kind::Untyped, 17, &[root(3)]));
        done(s.retype(allowance, Kind::Untyped, 16, &[root(4)]));
    }
    assert!(pending_seen > 5);
}

/// One destruction takes over another whose own zombie sits in a CNode that
/// has already been emptied and set aside. That CNode must go too.
#[test]
fn taking_over_a_destruction_releases_what_it_had_set_aside() {
    let mut set_aside_seen = false;
    for steps in 1..30 {
        let mut s = boot();
        let u = S::BOOT_UNTYPED_SLOT;
        done(s.retype(u, Kind::CNode, 0, &[root(4), root(5)]));
        let (m, r2) = (obj_of(&s, root(4)), obj_of(&s, root(5)));
        // Y: an untyped capability inside R2. R is made through it, and
        // R's only capability is put in M.
        done(s.copy_owner(u, slot(r2, 0), Rights::ALL));
        done(s.retype(slot(r2, 0), Kind::CNode, 0, &[slot(m, 0)]));
        let r = obj_of(&s, slot(m, 0));
        // M's only capability goes into R: the two hold each other.
        done(s.move_cap(root(4), slot(r, 0)));
        s.check().unwrap();
        // Start destroying R and stop part of the way.
        let first = s.delete(slot(m, 0), steps);
        s.check().unwrap();
        if first == Ok(Progress::Done) {
            continue;
        }
        set_aside_seen = true;
        // Destroying R2 deletes Y and so everything made through it: it
        // meets R's zombie and takes that destruction over.
        stepwise(&mut s, |s| s.delete(root(5), 1)).unwrap();
        assert!(s.is_quiescent(), "stopped after {steps} steps");
        for gone in [m, r, r2] {
            assert_eq!(s.object_kind(gone), None, "stopped after {steps} steps");
        }
        done(s.retype(u, Kind::Untyped, 19, &[root(2)]));
        done(s.retype(u, Kind::Untyped, 18, &[root(3)]));
    }
    assert!(set_aside_seen);
}
