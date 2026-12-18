//! Bounded proofs with Kani: for a small capability space, *every* sequence
//! of a few operations with *every* argument keeps the invariants and never
//! reaches an internal error. The random tests sample large spaces; these
//! exhaust small ones.
//!
//! Run with `sh scripts/columen-check.sh --kani` on a machine with Kani.

use crate::state::{Error, Kind, ObjId, Rights, SlotRef, State};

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

fn any_op(s: &mut S) {
    let budget: u32 = kani::any();
    kani::assume(budget <= 4);
    let r = match kani::any::<u8>() % 6 {
        0 => {
            let bits: u8 = kani::any();
            kani::assume(bits <= 12);
            s.retype(any_slot(), any_kind(), bits, &[any_slot()], budget)
        }
        1 => s.copy(
            any_slot(),
            any_slot(),
            Rights::from_bits(kani::any()),
            budget,
        ),
        2 => s.mint(
            any_slot(),
            any_slot(),
            Rights::from_bits(kani::any()),
            kani::any(),
            budget,
        ),
        3 => s.move_cap(any_slot(), any_slot(), budget),
        4 => s.delete(any_slot(), budget),
        _ => s.revoke(any_slot(), budget),
    };
    assert!(r != Err(Error::Internal));
}

#[kani::proof]
#[kani::unwind(14)]
fn three_operations_keep_the_invariants() {
    let Ok(mut s) = S::boot(13) else { return };
    any_op(&mut s);
    any_op(&mut s);
    any_op(&mut s);
    assert!(s.check().is_ok());
}

#[kani::proof]
fn rights_only_narrow() {
    let a = Rights::from_bits(kani::any());
    let b = Rights::from_bits(kani::any());
    assert!(a.intersect(b).subset_of(a));
    assert!(a.intersect(b).subset_of(b));
    assert!(a.subset_of(Rights::ALL));
}
