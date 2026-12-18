//! Executable model of Columen's capability space.
//!
//! This crate is the specification, written as code, of the part of the
//! kernel that decides who may reach what: objects, capabilities, the
//! derivation tree, and the operations `retype`, `copy`, `mint`, `move`,
//! `delete` and `revoke` (kernel spec §3 and §4.2). The kernel proper will be
//! checked against it three ways: refinement proofs, lockstep fuzzing, and
//! the invariant checks of [`State::check`] in checking builds.
//!
//! What the model fixes, and the kernel must match:
//!
//! - **Every step is O(1).** Operations that can touch many capabilities
//!   (`delete` of a capability with children, `revoke`, destroying a CNode)
//!   are sequences of constant-time steps. Each takes a step budget and
//!   returns [`Progress::Preempted`] when it runs out; calling the same
//!   operation again continues. The state satisfies every invariant between
//!   any two steps.
//! - **The tree needs no parent pointer.** A slot links to its first child,
//!   its next sibling, and a `prev` that is either the previous sibling or,
//!   for a first child, the parent. That is what makes `move` and the
//!   reparenting in `delete` constant-time.
//! - **Revocation is complete.** A slot being revoked is marked; if it is
//!   removed for any reason before the revoke finishes, its descendants are
//!   deleted with it and are never handed to its parent.
//! - **Destruction is never left pending behind new work.** Objects whose
//!   last capability is gone are queued; every operation finishes that queue
//!   before doing anything else.
//!
//! What the model leaves out on purpose: threads, IPC, address spaces and
//! scheduling (later models), authority checks on the *invoking* capability
//! (the invocation layer), and physical layout. The object table is an
//! abstraction: the kernel finds an object in the memory it was made from.
#![no_std]

mod invariants;
mod ops;
mod state;
mod tree;

pub use invariants::Violation;
pub use state::{
    Cap, Error, Kind, ObjId, Progress, Rights, SlotRef, State, CNODE_BITS, ENDPOINT_BITS,
    FRAME_BITS, MAX_RETYPE, MAX_UNTYPED_BITS, MIN_UNTYPED_BITS, NOTIFICATION_BITS,
};

#[cfg(kani)]
mod proofs;
