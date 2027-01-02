//! Which partitions a disk has (docs/spec/columen-partitions.md): it reads
//! the disk's table, and the program says to the disk's driver where those
//! are that the plan has a use for.
//!
//! The disk is a stranger's: no sum here may wrap, no walk is without an
//! end, and nothing of a table is used that is not wholly in order.
#![no_std]

pub mod keep;
pub mod new;
pub mod old;
pub mod plan;
pub mod table;
pub mod wanted;

#[cfg(test)]
mod tests;

/// The bytes of a sector.
pub const SECTOR: usize = columen_disk::SECTOR;
/// Those of one.
pub type Block = [u8; SECTOR];

/// The most partitions that a table can have.
pub const MOST: usize = 1024;

/// A disk that can be read.
pub trait Disk {
    /// How many sectors it has.
    fn sectors(&self) -> u64;
    /// Read this one, which the disk has.
    ///
    /// # Errors
    /// [`Missed`].
    fn read(&mut self, sector: u64, into: &mut Block) -> Result<(), Missed>;
}

/// Why a sector was not read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Missed {
    /// The disk can't read this one.
    Failed,
    /// Nobody is there to read it, or not now.
    Gone,
}

/// What is said to be in a partition.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// The number of a table of the old kind.
    Old(u8),
    /// The sixteen bytes of a table of the new kind, as they are on the
    /// disk.
    New([u8; 16]),
    /// It is the whole disk, without a table.
    Whole,
}

/// A partition.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Part {
    /// Which one: its row in the table, from one on. Those within another
    /// one in a table of the old kind begin at five.
    pub number: u32,
    /// What is said to be in it.
    pub kind: Kind,
    /// Its own identity, if the table has any.
    pub unique: Option<[u8; 16]>,
    /// The first sector.
    pub first: u64,
    /// How many there are, at least one.
    pub count: u64,
    /// The table says that it is not to be written.
    pub read_only: bool,
}

/// Why there are no partitions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// See [`Missed::Gone`].
    Gone,
    /// The table is damaged, or a sector of it can't be read.
    Damaged,
}

impl From<Missed> for No {
    fn from(missed: Missed) -> No {
        match missed {
            Missed::Failed => No::Damaged,
            Missed::Gone => No::Gone,
        }
    }
}

/// Some bytes at a place, if they are all there.
fn bytes<const N: usize>(all: &[u8], at: usize) -> Option<[u8; N]> {
    all.get(at..)?.first_chunk().copied()
}

fn word(all: &[u8], at: usize) -> Option<u32> {
    bytes(all, at).map(u32::from_le_bytes)
}

fn long(all: &[u8], at: usize) -> Option<u64> {
    bytes(all, at).map(u64::from_le_bytes)
}

/// Which sectors partitions have, to see that no two of them have one in
/// common.
#[derive(Debug)]
pub struct Spans<'a> {
    all: &'a mut [(u64, u64)],
    count: usize,
}

impl<'a> Spans<'a> {
    /// None yet, with this room: for [`MOST`], or a table that has more is
    /// damaged.
    pub fn over(all: &'a mut [(u64, u64)]) -> Spans<'a> {
        Spans { all, count: 0 }
    }

    fn clear(&mut self) {
        self.count = 0;
    }

    /// This one too, from its first sector to its last.
    fn add(&mut self, first: u64, last: u64) -> Option<()> {
        *self.all.get_mut(self.count)? = (first, last);
        self.count = self.count.checked_add(1)?;
        Some(())
    }

    /// Whether no two meet.
    fn are_apart(&mut self) -> bool {
        let Some(all) = self.all.get_mut(..self.count) else {
            return false;
        };
        all.sort_unstable();
        let pairs = all.iter().zip(all.iter().skip(1));
        pairs
            .into_iter()
            .all(|((_, last), (first, _))| last < first)
    }
}
