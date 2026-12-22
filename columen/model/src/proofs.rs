//! Bounded proofs with Kani: for a small capability space, *every* sequence
//! of a few operations with *every* argument keeps the invariants and never
//! reaches an internal error. The random tests sample large spaces; these
//! exhaust small ones.
//!
//! Run with `sh scripts/columen-check.sh --kani` on a machine with Kani.

use crate::state::{Access, Error, Kind, ObjId, Progress, Rights, SlotRef, State};

type S = State<4, 3>;

fn any_slot() -> SlotRef {
    let cnode: u16 = kani::any();
    let index: u16 = kani::any();
    kani::assume(cnode <= 4 && index <= 3);
    SlotRef {
        cnode: ObjId(cnode),
        index,
    }
}

fn any_kind() -> Kind {
    match kani::any::<u8>() % 9 {
        0 => Kind::Untyped,
        1 => Kind::CNode,
        2 => Kind::Endpoint,
        3 => Kind::Notification,
        4 => Kind::Frame,
        5 => Kind::AddressSpace,
        6 => Kind::DmaDomain,
        7 => Kind::IommuControl,
        _ => Kind::ExecGrant,
    }
}

fn done(r: Result<(), Error>) -> Result<Progress, Error> {
    r.map(|()| Progress::Done)
}

fn any_op(s: &mut S) -> Result<Progress, Error> {
    let budget: u32 = kani::any();
    kani::assume(budget <= 4);
    let r = match kani::any::<u8>() % 13 {
        0 => {
            let bits: u8 = kani::any();
            kani::assume(bits <= 12);
            done(s.retype(any_slot(), any_kind(), bits, &[any_slot()]))
        }
        1 => done(s.copy(any_slot(), any_slot(), Rights::from_bits(kani::any()))),
        2 => done(s.mint(
            any_slot(),
            any_slot(),
            Rights::from_bits(kani::any()),
            kani::any(),
        )),
        3 => done(s.move_cap(any_slot(), any_slot())),
        4 => s.delete(any_slot(), budget),
        5 => done(s.copy_owner(any_slot(), any_slot(), Rights::from_bits(kani::any()))),
        6 => {
            let access = match kani::any::<u8>() % 3 {
                0 => Access::Read,
                1 => Access::Write,
                _ => Access::Exec,
            };
            let grant = kani::any::<bool>().then(any_slot);
            done(s.map(any_slot(), any_slot(), access, grant))
        }
        7 => done(s.unmap(any_slot())),
        8 => done(s.seal(any_slot())),
        9 => done(s.bind_grant(any_slot(), any_slot(), any_slot())),
        10 => done(s.store(any_slot())),
        11 => done(s.endorse(any_slot(), any_slot(), any_slot())),
        _ => s.revoke(any_slot(), budget),
    };
    assert!(r != Err(Error::Internal));
    r
}

/// Every sequence of three operations keeps the invariants. The `cover`
/// lines make the run report whether the interesting states were reached at
/// all: a proof that reaches none of them proves nothing. The unwind bound
/// has to exceed the longest loop in `check` (13 passes for `State<4, 3>`).
#[kani::proof]
#[kani::unwind(14)]
fn three_operations_keep_the_invariants() {
    let Ok(mut s) = S::boot(13) else {
        // Boot with these sizes cannot fail; if it did the proof would be
        // empty, so make that a failure rather than a silent pass.
        panic!("boot failed");
    };
    let first = any_op(&mut s);
    let second = any_op(&mut s);
    let third = any_op(&mut s);
    assert!(s.check().is_ok());
    kani::cover!(first == Ok(Progress::Done) && second == Ok(Progress::Done));
    kani::cover!(third == Ok(Progress::Preempted));
    kani::cover!(!s.is_quiescent());
    kani::cover!(s.object_kind(ObjId(2)).is_some());
    kani::cover!(third == Err(Error::RevokeInProgress));
}

/// The reduced form of the harness above that completes: one operation of
/// any kind with any arguments, from the booted state.
#[kani::proof]
#[kani::unwind(14)]
fn one_operation_keeps_the_invariants() {
    let Ok(mut s) = S::boot(13) else {
        panic!("boot failed");
    };
    let first = any_op(&mut s);
    assert!(s.check().is_ok());
    kani::cover!(first == Ok(Progress::Done));
    kani::cover!(first == Ok(Progress::Preempted));
    kani::cover!(!s.is_quiescent());
    kani::cover!(s.object_kind(ObjId(2)).is_some());
}

/// Two operations of any kind with any arguments, from the booted state.
#[kani::proof]
#[kani::unwind(14)]
fn two_operations_keep_the_invariants() {
    let Ok(mut s) = S::boot(13) else {
        panic!("boot failed");
    };
    let first = any_op(&mut s);
    let second = any_op(&mut s);
    assert!(s.check().is_ok());
    kani::cover!(first == Ok(Progress::Done) && second == Ok(Progress::Done));
    kani::cover!(second == Ok(Progress::Preempted));
    kani::cover!(!s.is_quiescent());
    kani::cover!(s.object_kind(ObjId(2)).is_some());
    kani::cover!(second == Err(Error::RevokeInProgress));
}

/// Two revokes, one beneath the other, with their steps in any order and
/// either of them given up at any point (review finding C2-1). Whatever
/// happens: the invariants hold, nothing changes place, and when the lower
/// revoke reports completion nothing derived from its capability is left.
/// Six steps.
#[kani::proof]
#[kani::unwind(14)]
fn nested_revokes_in_any_order() {
    nested_revokes::<6>();
}

/// The same with three steps.
#[kani::proof]
#[kani::unwind(14)]
fn nested_revokes_three_steps() {
    nested_revokes::<3>();
}

fn nested_revokes<const STEPS: usize>() {
    type T = State<3, 7>;
    let Ok(mut s) = T::boot(13) else {
        panic!("boot failed");
    };
    let at = |index: u16| SlotRef {
        cnode: T::ROOT_CNODE,
        index,
    };
    // A in slot 2; T copied from A; D and E copied from T.
    let built = s
        .retype(T::BOOT_UNTYPED_SLOT, Kind::Endpoint, 0, &[at(2)])
        .and_then(|()| s.copy_owner(at(2), at(3), Rights::ALL))
        .and_then(|()| s.copy_owner(at(3), at(4), Rights::ALL))
        .and_then(|()| s.copy_owner(at(3), at(5), Rights::ALL));
    assert!(built.is_ok());
    let mut lower_done = false;
    for _ in 0..STEPS {
        match kani::any::<u8>() % 4 {
            0 => {
                let _ = s.revoke(at(2), 1);
            }
            1 => lower_done = s.revoke(at(3), 1) == Ok(Progress::Done),
            2 => {
                let _ = s.abort_revoke(at(2));
            }
            _ => {
                let _ = s.abort_revoke(at(3));
            }
        }
        assert!(s.check().is_ok());
        // What is left hangs where it did.
        for d in [at(4), at(5)] {
            if let Ok(Some(_)) = s.cap(d) {
                assert!(s.parent_of(d) == Ok(Some(at(3))));
                assert!(s.cap(at(3)) != Ok(None));
            }
        }
        if lower_done {
            assert!(s.cap(at(4)) == Ok(None) && s.cap(at(5)) == Ok(None));
        }
    }
    kani::cover!(lower_done);
    kani::cover!(s.cap(at(3)) == Ok(None));
    kani::cover!(s.is_revoking(at(2)) == Ok(true) && s.is_revoking(at(3)) == Ok(true));
}

/// The rights type itself: masks only narrow. This says nothing about the
/// model's operations; the harness above does.
#[kani::proof]
fn rights_only_narrow() {
    let a = Rights::from_bits(kani::any());
    let b = Rights::from_bits(kani::any());
    assert!(a.intersect(b).subset_of(a));
    assert!(a.intersect(b).subset_of(b));
    assert!(a.subset_of(Rights::ALL));
}
