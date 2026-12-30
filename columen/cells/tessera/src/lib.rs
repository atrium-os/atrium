//! A Tessera volume that is read: one file system behind
//! [`columen_files`]. Nothing on the disk is believed
//! (docs/spec/columen-store.md §5).
#![cfg_attr(not(test), no_std)]

/// The number by which it knows the disk that the volume is on.
pub const TO_DISK: u32 = 1;
/// And the log.
pub const TO_LOG: u32 = 2;

pub mod change;
pub(crate) mod collector;
pub mod commit;
pub mod making;
pub mod names;
pub mod nodes;
pub mod packs;
pub mod pens;
pub mod press;
pub mod runs;
pub mod tree;
pub mod volume;

#[cfg(test)]
mod tests;
