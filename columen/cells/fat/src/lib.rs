//! FAT and exFAT volumes as a file system of `columen_files`
//! (docs/spec/columen-fat.md): what sticks, cards and the partition that
//! firmware starts from have.
//!
//! What is on the disk is a stranger's: every number of it is held against
//! the volume before it is used, no sum here may wrap, and no walk is
//! without an end.
#![cfg_attr(not(test), no_std)]

pub mod chains;
pub mod desk;
pub mod directory;
pub mod layout;
pub mod making;
pub mod names;
pub mod times;
pub mod volume;
mod write;

#[cfg(test)]
mod tests;

/// Two bytes at a place, the first the lowest; nought if they are not
/// there, as for the next two.
fn short(all: &[u8], at: usize) -> u16 {
    let two = all.get(at..).and_then(<[u8]>::first_chunk);
    u16::from_le_bytes(two.copied().unwrap_or_default())
}

fn word(all: &[u8], at: usize) -> u32 {
    let four = all.get(at..).and_then(<[u8]>::first_chunk);
    u32::from_le_bytes(four.copied().unwrap_or_default())
}

fn long(all: &[u8], at: usize) -> u64 {
    let eight = all.get(at..).and_then(<[u8]>::first_chunk);
    u64::from_le_bytes(eight.copied().unwrap_or_default())
}

fn byte(all: &[u8], at: usize) -> u8 {
    all.get(at).copied().unwrap_or(0)
}
