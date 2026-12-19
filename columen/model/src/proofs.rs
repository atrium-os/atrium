//! Bounded proofs with Kani, for what Kani can finish.
//!
//! The whole-state claim (every sequence of a few operations with every
//! argument keeps every invariant) is NOT proved here. With any symbolic
//! argument, the invariant check over a symbolic state exhausts 14 GB in
//! CBMC's symbolic execution, even for one operation on a four-object
//! state (first Kani run, finding K-1). That claim is checked instead by
//! exhaustive enumeration in `tests/exhaustive.rs`, which is a test,
//! complete within its stated bounds, and not a proof. Proofs of the
//! operations themselves belong to Verus, on `columen-core`.
//!
//! Run with `sh scripts/columen-check.sh --kani`.

use crate::state::{Rights, State};

/// Boot leaves every invariant in place, and the invariant check itself
/// has no arithmetic overflow, no index out of range and no loop past its
/// bound on that state.
#[kani::proof]
#[kani::unwind(18)]
fn boot_keeps_the_invariants() {
    let Ok(s) = State::<4, 4>::boot_full(13) else {
        // Boot with these sizes cannot fail; if it did the proof would be
        // empty, so make that a failure rather than a silent pass.
        panic!("boot failed");
    };
    assert!(s.check().is_ok());
    assert!(s.is_quiescent());
}

/// The rights type itself: masks only narrow. This says nothing about the
/// model's operations; the exhaustive tests do.
#[kani::proof]
fn rights_only_narrow() {
    let a = Rights::from_bits(kani::any());
    let b = Rights::from_bits(kani::any());
    assert!(a.intersect(b).subset_of(a));
    assert!(a.intersect(b).subset_of(b));
    assert!(a.subset_of(Rights::ALL));
}
