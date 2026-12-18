//! Bounded proofs with Kani: for a small capability space, *every* sequence
//! of a few operations with *every* argument keeps the invariants and never
//! reaches an internal error. The random tests sample large spaces; these
//! exhaust small ones.
//!
//! Run with `sh scripts/columen-check.sh --kani` on a machine with Kani.

use crate::state::{Error, Kind, ObjId, Progress, Rights, SlotRef, State};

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
    match kani::any::<u8>() % 5 {
        0 => Kind::Untyped,
        1 => Kind::CNode,
        2 => Kind::Endpoint,
        3 => Kind::Notification,
        _ => Kind::Frame,
    }
}

fn done(r: Result<(), Error>) -> Result<Progress, Error> {
    r.map(|()| Progress::Done)
}

fn any_op(s: &mut S) -> Result<Progress, Error> {
    let budget: u32 = kani::any();
    kani::assume(budget <= 4);
    let r = match kani::any::<u8>() % 6 {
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
        _ => s.revoke(any_slot(), budget),
    };
    assert!(r != Err(Error::Internal));
    r
}

/// Every sequence of three operations keeps the invariants. The `cover`
/// lines make the run report whether the interesting states were reached at
/// all: a proof that reaches none of them proves nothing. The unwind bound
/// has to exceed the longest loop in `check`; it is tuned when the harness
/// is first run (see `columen/TRUSTED.md`: not yet run).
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
