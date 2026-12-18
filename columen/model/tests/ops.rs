//! Each operation of the capability-space model, case by case.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{
    Error, Kind, ObjId, Progress, Rights, SlotRef, State, ENDPOINT_BITS, FRAME_BITS,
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
fn done(r: Result<Progress, Error>) {
    assert_eq!(r, Ok(Progress::Done));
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
    done(s.retype(
        S::BOOT_UNTYPED_SLOT,
        Kind::Endpoint,
        0,
        &[root(2), root(3)],
        BIG,
    ));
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
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2)], BIG));
    let before = s.clone();
    let u = S::BOOT_UNTYPED_SLOT;
    assert_eq!(
        s.retype(root(2), Kind::Endpoint, 0, &[root(3)], BIG),
        Err(Error::WrongKind)
    );
    assert_eq!(
        s.retype(root(4), Kind::Endpoint, 0, &[root(3)], BIG),
        Err(Error::EmptySlot)
    );
    assert_eq!(
        s.retype(u, Kind::Endpoint, 0, &[root(2)], BIG),
        Err(Error::OccupiedSlot)
    );
    assert_eq!(
        s.retype(u, Kind::Endpoint, 0, &[root(3), root(3)], BIG),
        Err(Error::BadArgument)
    );
    assert_eq!(
        s.retype(u, Kind::Endpoint, 0, &[], BIG),
        Err(Error::BadArgument)
    );
    assert_eq!(
        s.retype(u, Kind::Endpoint, 5, &[root(3)], BIG),
        Err(Error::BadArgument)
    );
    assert_eq!(
        s.retype(u, Kind::Untyped, 20, &[root(3)], BIG),
        Err(Error::BadArgument)
    );
    assert_eq!(
        s.retype(u, Kind::Untyped, 3, &[root(3)], BIG),
        Err(Error::BadArgument)
    );
    assert_eq!(
        s.retype(u, Kind::Endpoint, 0, &[root(9)], BIG),
        Err(Error::InvalidSlot)
    );
    assert_eq!(s, before);
}

#[test]
fn retype_runs_out_of_memory_exactly_at_the_end_of_the_untyped() {
    // 2^13 units hold two frames of 2^12 and nothing more.
    let mut s = S::boot(FRAME_BITS + 1).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Frame, 0, &[root(2), root(3)], BIG));
    assert_eq!(
        s.retype(u, Kind::Endpoint, 0, &[root(4)], BIG),
        Err(Error::NoMemory)
    );
    s.check().unwrap();
    // An endpoint first leaves room for only one aligned frame.
    let mut s = S::boot(FRAME_BITS + 1).unwrap();
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)], BIG));
    done(s.retype(u, Kind::Frame, 0, &[root(3)], BIG));
    assert_eq!(
        s.retype(u, Kind::Frame, 0, &[root(4)], BIG),
        Err(Error::NoMemory)
    );
    s.check().unwrap();
}

#[test]
fn an_object_may_fill_its_untyped_exactly() {
    // Found by the random tests: the invariant check once rejected this.
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Untyped, FRAME_BITS, &[root(2)], BIG));
    done(s.retype(root(2), Kind::Frame, 0, &[root(3)], BIG));
    s.check().unwrap();
    assert_eq!(
        s.retype(root(2), Kind::Endpoint, 0, &[root(4)], BIG),
        Err(Error::NoMemory)
    );
}

#[test]
fn retype_needs_the_write_right() {
    let mut s = boot();
    done(s.copy(S::BOOT_UNTYPED_SLOT, root(2), Rights::READ, BIG));
    assert_eq!(
        s.retype(root(2), Kind::Endpoint, 0, &[root(3)], BIG),
        Err(Error::NoRights)
    );
    s.check().unwrap();
}

#[test]
fn copy_only_removes_rights() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Frame, 0, &[root(2)], BIG));
    done(s.copy(root(2), root(3), Rights::READ.union(Rights::WRITE), BIG));
    // Asking for more than the source has does not add anything.
    done(s.copy(root(3), root(4), Rights::ALL, BIG));
    done(s.copy(root(4), root(5), Rights::READ, BIG));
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
    assert_eq!(
        s.copy(root(6), root(7), Rights::ALL, BIG),
        Err(Error::EmptySlot)
    );
    assert_eq!(
        s.copy(root(2), root(3), Rights::ALL, BIG),
        Err(Error::OccupiedSlot)
    );
}

#[test]
fn mint_badges_once_and_only_endpoints_and_notifications() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)], BIG));
    done(s.retype(u, Kind::Frame, 0, &[root(3)], BIG));
    done(s.mint(root(2), root(4), Rights::ALL, 7, BIG));
    assert_eq!(s.cap(root(4)).unwrap().unwrap().badge, 7);
    // A copy of a badged capability keeps the badge; it cannot be changed.
    done(s.copy(root(4), root(5), Rights::READ, BIG));
    assert_eq!(s.cap(root(5)).unwrap().unwrap().badge, 7);
    assert_eq!(
        s.mint(root(4), root(6), Rights::ALL, 9, BIG),
        Err(Error::NotBadgeable)
    );
    assert_eq!(
        s.mint(root(3), root(6), Rights::ALL, 9, BIG),
        Err(Error::NotBadgeable)
    );
    assert_eq!(
        s.mint(root(2), root(6), Rights::ALL, 0, BIG),
        Err(Error::BadArgument)
    );
    s.check().unwrap();
}

#[test]
fn move_keeps_the_place_in_the_tree() {
    let mut s = boot();
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2)], BIG));
    done(s.copy(root(2), root(3), Rights::ALL, BIG));
    done(s.copy(root(3), root(4), Rights::ALL, BIG));
    done(s.copy(root(3), root(5), Rights::ALL, BIG));
    done(s.move_cap(root(3), root(6), BIG));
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
    done(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[root(2)], BIG));
    done(s.copy(root(2), root(3), Rights::ALL, BIG));
    done(s.copy(root(3), root(4), Rights::READ, BIG));
    done(s.copy(root(3), root(5), Rights::READ, BIG));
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
    done(s.retype(u, Kind::Frame, 0, &[root(2)], BIG));
    done(s.copy(root(2), root(3), Rights::READ, BIG));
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
    done(s.retype(u, Kind::Frame, 0, &all, BIG));
    done(s.revoke(u, BIG));
    done(s.retype(u, Kind::Frame, 0, &all, BIG));
    s.check().unwrap();
}

#[test]
fn destroying_a_cnode_removes_what_it_holds() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::CNode, 0, &[root(2)], BIG));
    let n = obj_of(&s, root(2));
    // The only capability to an endpoint lives inside the new CNode.
    done(s.retype(u, Kind::Endpoint, 0, &[slot(n, 0)], BIG));
    let ep = obj_of(&s, slot(n, 0));
    // A second CNode is reachable only from inside the first.
    done(s.retype(u, Kind::CNode, 0, &[slot(n, 1)], BIG));
    let inner = obj_of(&s, slot(n, 1));
    done(s.retype(u, Kind::Frame, 0, &[slot(inner, 3)], BIG));
    let frame = obj_of(&s, slot(inner, 3));
    s.check().unwrap();

    done(s.delete(root(2), BIG));
    s.check().unwrap();
    for gone in [n, ep, inner, frame] {
        assert_eq!(s.object_kind(gone), None);
    }
    assert_eq!(s.cap(slot(n, 0)), Err(Error::InvalidSlot));
    // Everything made from the untyped is gone, so it is empty again.
    done(s.retype(u, Kind::Untyped, 19, &[root(2), root(3)], BIG));
}

#[test]
fn revoking_an_untyped_destroys_everything_made_from_it() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Untyped, 16, &[root(2)], BIG));
    done(s.retype(root(2), Kind::Endpoint, 0, &[root(3), root(4)], BIG));
    done(s.mint(root(3), root(5), Rights::ALL, 1, BIG));
    done(s.copy(root(5), root(6), Rights::READ, BIG));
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
fn an_untyped_nobody_can_name_lives_until_its_objects_are_gone() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Untyped, 16, &[root(2)], BIG));
    done(s.retype(root(2), Kind::Endpoint, 0, &[root(3)], BIG));
    let (inner, ep) = (obj_of(&s, root(2)), obj_of(&s, root(3)));
    done(s.delete(root(2), BIG));
    s.check().unwrap();
    assert_eq!(
        s.object_kind(inner),
        Some(Kind::Untyped),
        "its endpoint is still alive"
    );
    assert_eq!(
        s.parent_of(root(3)),
        Ok(Some(u)),
        "and still under the outer untyped"
    );
    done(s.delete(root(3), BIG));
    s.check().unwrap();
    assert_eq!(s.object_kind(ep), None);
    assert_eq!(s.object_kind(inner), None);
    // The outer untyped is empty again.
    done(s.retype(u, Kind::Untyped, 19, &[root(2), root(3)], BIG));
}

#[test]
fn every_operation_finishes_one_step_at_a_time() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)], BIG));
    for i in 3..8 {
        done(s.copy(root(2), root(i), Rights::ALL, BIG));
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
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)], BIG));
    done(s.copy(root(2), root(3), Rights::ALL, BIG));
    let before = s.clone();
    assert_eq!(s.revoke(root(2), 0), Ok(Progress::Preempted));
    assert!(s.cap(root(3)).unwrap().is_some());
    assert!(s.is_revoking(root(2)).unwrap());
    done(s.revoke(root(2), BIG));
    assert_ne!(s, before);
}

#[test]
fn nothing_can_be_derived_from_a_capability_being_revoked() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2), root(3), root(4)], BIG));
    assert_eq!(s.revoke(u, 1), Ok(Progress::Preempted));
    s.check().unwrap();
    assert!(s.is_revoking(u).unwrap());
    assert_eq!(
        s.copy(u, root(5), Rights::ALL, BIG),
        Err(Error::RevokeInProgress)
    );
    assert_eq!(
        s.retype(u, Kind::Frame, 0, &[root(5)], BIG),
        Err(Error::RevokeInProgress)
    );
    done(s.revoke(u, BIG));
    assert!(!s.is_revoking(u).unwrap());
    done(s.retype(u, Kind::Frame, 0, &[root(5)], BIG));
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
        done(s.retype(u, Kind::CNode, 0, &[root(2)], BIG));
        let a = obj_of(&s, root(2));
        // X: a copy of the untyped capability, first placed in CNode A.
        done(s.copy(u, slot(a, 0), Rights::ALL, BIG));
        // Through X: an endpoint with a copy, then CNode B.
        done(s.retype(slot(a, 0), Kind::Endpoint, 0, &[root(4)], BIG));
        done(s.copy(root(4), root(5), Rights::READ, BIG));
        done(s.retype(slot(a, 0), Kind::CNode, 0, &[root(3)], BIG));
        let b = obj_of(&s, root(3));
        let ep = obj_of(&s, root(4));
        // Move X into B. B's only capability, root(3), is X's first child.
        done(s.move_cap(slot(a, 0), slot(b, 0), BIG));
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
fn deleting_a_capability_under_revoke_deletes_what_is_left_beneath_it() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::Endpoint, 0, &[root(2)], BIG));
    for i in 3..7 {
        done(s.copy(root(2), root(i), Rights::ALL, BIG));
    }
    assert_eq!(s.revoke(root(2), 2), Ok(Progress::Preempted));
    assert!(s.is_revoking(root(2)).unwrap());
    let ep = obj_of(&s, root(2));
    done(s.delete(root(2), BIG));
    s.check().unwrap();
    for i in 2..7 {
        assert_eq!(s.cap(root(i)), Ok(None));
    }
    assert_eq!(s.object_kind(ep), None);
}

#[test]
fn deleting_the_root_cnodes_own_capability_destroys_everything() {
    let mut s = boot();
    let u = S::BOOT_UNTYPED_SLOT;
    done(s.retype(u, Kind::CNode, 0, &[root(2)], BIG));
    let n = obj_of(&s, root(2));
    done(s.retype(u, Kind::Endpoint, 0, &[slot(n, 0), root(3)], BIG));
    stepwise(&mut s, |s| s.delete(S::ROOT_CNODE_SLOT, 1)).unwrap_or(());
    done(s.settle(BIG));
    s.check().unwrap();
    for i in 0..16 {
        assert_eq!(s.object_kind(ObjId(i)), None);
    }
}
