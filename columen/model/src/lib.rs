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
//! - **Every step is O(1), and every operation is bounded by what its
//!   caller asked for.** `copy`, `mint`, `move` and `retype` are
//!   constant-time and never do anyone else's work. `delete` and `revoke`
//!   are sequences of constant-time steps; each takes a step budget and
//!   returns [`Progress::Preempted`] when it runs out, and calling it again
//!   continues. The state satisfies every invariant between any two steps.
//! - **The tree needs no parent pointer.** A slot links to its first and
//!   last child and to its neighbours; only the two ends of a list of
//!   children point at the parent. That makes `move`, and handing all of a
//!   slot's children to its parent, constant-time whatever the number of
//!   children.
//! - **Revocation is complete and cannot be outrun.** From the moment a
//!   revoke begins on a capability, nothing can be derived from its object,
//!   or from anything made from that object's memory, until the revoke
//!   ends. So what there is to remove only shrinks. If the slot is removed
//!   for any reason first, its descendants are deleted with it. Starting a
//!   revoke needs [`Rights::REVOKE`], because it stops the other holders of
//!   the object deriving from it while it runs.
//! - **What is made from untyped memory goes with the capability it was
//!   made through.** Deleting an untyped capability deletes what was
//!   derived from it, like a revoke. An object therefore always hangs under
//!   a capability to its own untyped object, where a revoke finds it.
//! - **Whoever destroys pays.** The last capability to a CNode, once
//!   deleted, stays in its slot as a *zombie* until the CNode has been
//!   emptied. That work is done by whoever deletes that slot or revokes
//!   above it, and by nobody else.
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
