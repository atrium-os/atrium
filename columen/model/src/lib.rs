//! Executable model of Columen's capability space, and of frames, mappings
//! and sealing.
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
//! - **Revocation is complete, cannot be outrun, and moves nothing.** A
//!   revoke removes leaves first. So a capability never goes before what
//!   was derived from it, and whatever is left when a revoke stops early
//!   hangs exactly where it did. While a revoke runs, nothing can be
//!   derived from its object, or from anything made from that object's
//!   memory, and nothing can be put into a CNode made from it; so the work
//!   only shrinks. To find the next leaf in bounded time, a capability can
//!   be at most [`MAX_DEPTH`] derivations from the top of its tree.
//! - **Stopping the other holders is the owner's right.** A revoke needs
//!   [`Rights::REVOKE`], and so does making objects from untyped memory.
//!   `mint` and `copy` never pass the right on; [`State::copy_owner`] is the
//!   explicit way to make a co-owner. The mark costs a step before it goes
//!   up, the capability being revoked through cannot be moved, and the
//!   kernel gives a revoke up ([`State::abort_revoke`]) when its thread can
//!   no longer be relied on to finish it.
//! - **What is made from untyped memory goes with the capability it was
//!   made through.** Deleting an untyped capability that could make objects
//!   deletes what was derived from it, like a revoke. An object therefore
//!   always hangs under a capability to its own untyped object, where a
//!   revoke finds it. Deleting any other capability passes its copies to
//!   its parent, in one step.
//! - **Whoever destroys pays.** The last capability to a CNode, once
//!   deleted, stays in its slot as a *zombie* until the CNode has been
//!   emptied. That work is done by whoever deletes that slot or revokes
//!   above it, and by nobody else.
//!
//! - **A frame is never writable and executable at once, and a sealed
//!   frame never changes.** One mapping per capability, recorded in the
//!   capability; three counts per frame. `seal` is refused while anything,
//!   a CPU mapping or a device, can write the frame, and afterwards nothing
//!   can for as long as the frame exists (kernel spec §3.6).
//! - **Authority is not made from memory.** The ExecGrant and the
//!   IommuControl (and the SchedControl, [`State::boot_with_sched`], for
//!   processor time) are made at boot ([`State::boot_full`]) and `retype`
//!   refuses them. Binding a grant to an address space makes a new, bound
//!   capability and changes no other; sealing and binding are the owner's
//!   operations. Code runs only from a sealed frame for which a holder of the
//!   unbound grant made a ticket (gone when the grant is revoked), or, with a bound grant, in the one address
//!   space of a cell allowed to generate code.
//!
//! A second, separate model in this crate ([`Machine`]) covers what the
//! capability model treats as instant: several cores, the one kernel lock,
//! and the time a removed mapping lingers in a TLB (kernel spec §5.5).
//!
//! A third model ([`Joined`]) puts the two together: the capability
//! model's operations as kernel calls made by several cores, each with a
//! TLB, under the waiting rules of §5.5.
//!
//! What the capability model leaves out on purpose: threads, IPC, page
//! tables and scheduling (later models), authority checks on the *invoking* capability
//! (the invocation layer), and physical layout. The object table is an
//! abstraction: the kernel finds an object in the memory it was made from.
#![no_std]

mod addr;
mod clock;
mod cores;
mod devices;
mod frames;
mod invariants;
mod ipc;
mod irq;
mod joined;
mod lend;
mod notify;
mod ops;
mod ports;
mod ready;
mod second;
mod state;
mod threads;
mod tree;
mod view;
mod wait;
mod whom;

pub use addr::{Reach, SlotAddr};
pub use clock::{FOREVER, MOST_EXPIRED, MOST_PERIOD};
pub use cores::{Broken, Call, Machine, Mode, Outcome, Policy, Refusal, Step, StepError, Table};
pub use invariants::Violation;
pub use ipc::{Accept, Give, Kinds, MAX_MESSAGE_CAPS};
pub use irq::{
    Fired, Irq, ENTRIES, FIRST_LINE, MOST_LINES, MOST_SPAN, MOST_UNANSWERED, NO_VECTOR, REFUSED,
};
pub use joined::{
    JoinBroken, JoinError, JoinOutcome, JoinRules, JoinStep, Joined, KernelCall, Translation,
};
pub use joined::{MOST_STOOD_DOWN, RECORD_FULL, RECORD_ROOM, TLB_SIZE};
pub use lend::MAX_LEND_DEPTH;
pub use notify::{Signalled, Waited};
pub use ports::EVERY_PORT;
pub use ready::MOST_PASSED;
pub use state::{
    Access, Cap, Error, Kind, Mapping, ObjId, Progress, Rights, SlotRef, State, ADDRESS_SPACE_BITS,
    CNODE_BITS, DMA_DOMAIN_BITS, ENDPOINT_BITS, EXEC_GRANT_BITS, FRAME_BITS, HEADER_BITS,
    MAX_DEPTH, MAX_FRAME_BITS, MAX_RETYPE, MAX_TABLE_LEVELS, MAX_UNTYPED_BITS, MIN_UNTYPED_BITS,
    NOTIFICATION_BITS, PAGE_TABLE_BITS, REPLY_BITS, SCHED_CONTEXT_BITS, THREAD_BITS, ZERO_STEP,
};
pub use threads::MOST_LEVEL;
pub use view::{ObjView, SlotView};
pub use wait::{Answered, Named, Wait};

#[cfg(kani)]
mod proofs;
