//! `atrium-klp`: Clean-room host live-patch builder (`atrium-klp`) and
//! FreeBSD guest CLI (`klpctl`) for Atrium bootless updates.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod abi;
pub mod denylist;
pub mod diff;
pub mod dwarf;
pub mod emit;
pub mod sig;
