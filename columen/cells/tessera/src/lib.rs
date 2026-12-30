//! A Tessera volume that is read: one file system behind
//! [`columen_files`]. Nothing on the disk is believed
//! (docs/spec/columen-store.md §5).
#![cfg_attr(not(test), no_std)]

pub mod packs;
pub mod tree;
pub mod volume;

#[cfg(test)]
mod tests;
