//! Columen's kernel logic (design: `docs/spec/columen-core.md`).
//!
//! The behaviour is fixed by the kernel spec and by `columen-model`; this
//! crate is that behaviour on real memory. It has no `unsafe` code and
//! holds no reference into the memory it manages: every read and write
//! goes through the [`Mem`] trait by physical address, a word at a time,
//! so the same code runs on the host (over an array) and in the kernel
//! (over the direct map, two functions of the architecture crate).
//!
//! Built so far (step K1, first part): memory access, the layout of an
//! object's header and of a capability slot, and the handles through
//! which the rest of the kernel reaches them. Operations follow.
//!
//! Rules of this crate, checked by `scripts/columen-check.sh`:
//! no allocation and no growing static; a handle is made from a raw
//! address in `handle.rs` and nowhere else.
#![no_std]
// First part of K1: the layout has fields that only the operations of
// the second part read and write. This line goes when they exist.
#![allow(dead_code)]

mod check;
mod handle;
mod layout;
mod mem;

pub use check::Keys;
pub use handle::{CapWord, Header, NewHeader, SlotAt};
pub use layout::{HEADER_BYTES, HEADER_WORDS, MAX_PHYS_BITS, SLOT_BITS, SLOT_BYTES, SLOT_WORDS};
pub use mem::{ArrayMem, Fault, Mem, Phys};
