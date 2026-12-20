//! Columen's kernel logic (design: `docs/spec/columen-core.md`).
//!
//! The behaviour is fixed by the kernel spec and by `columen-model`; this
//! crate is that behaviour on real memory. It has no `unsafe` code and
//! holds no reference into the memory it manages: every read and write
//! goes through the [`Mem`] trait by physical address, a word at a time,
//! so the same code runs on the host (over an array) and in the kernel
//! (over the direct map, two functions of the architecture crate).
//!
//! Built so far (step K1): memory access, the layout of an object's
//! header and of a capability slot, the handles through which the rest
//! of the kernel reaches them, and the capability operations on
//! untyped memory and CNodes ([`Kernel`]).
//!
//! Rules of this crate, checked by `scripts/columen-check.sh`:
//! no allocation and no growing static; a handle is made from a raw
//! address in `handle.rs` and nowhere else.
#![no_std]

mod addr;
mod check;
mod handle;
mod kernel;
mod layout;
mod mem;
mod object;

pub use addr::Reach;
pub use check::Keys;
pub use handle::{CapWord, Header, NewHeader, SlotAt};
pub use kernel::{
    Boot, Kernel, Progress, SlotLinks, SlotName, Stop, BOOT_UNTYPED_INDEX, MAX_CNODE_SLOT_BITS,
    MAX_DEPTH, MAX_RETYPE, MAX_UNTYPED_BITS, MIN_UNTYPED_BITS, ROOT_CNODE_INDEX,
};
pub use layout::{HEADER_BYTES, HEADER_WORDS, MAX_PHYS_BITS, SLOT_BITS, SLOT_BYTES, SLOT_WORDS};
pub use mem::{ArrayMem, Fault, Mem, Phys};
