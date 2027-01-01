//! The disk driver (docs/spec/columen-disk.md): one disk, whose sectors it
//! serves to whoever the plan lets.
//!
//! [`service`] is the same for every disk. [`block`] is what a virtio
//! block device wants for a request, [`queue`] how any virtio device is
//! given one, and [`pci`] where such a device has its registers on PCI.
//! None of them knows a machine: each asks through a trait.
#![no_std]

pub mod areas;
pub mod block;
pub mod calls;
pub mod client;
pub mod driver;
pub mod pci;
pub mod queue;
pub mod service;

#[cfg(test)]
mod tests;

/// What the boot test's plan says of this driver is so.
#[cfg(test)]
const _: () = {
    use columen_supervisor::trial;
    assert!(trial::DISKS_DEVICES == calls::TO_DEVICES && trial::DISKS_LOG == calls::TO_LOG);
    assert!(trial::DISK_READS == calls::MAY_READ && trial::DISK_WRITES == calls::MAY_WRITE);
    assert!(trial::DISK_PLACES == calls::MAY_PLACE && trial::place(31) == calls::place(31));
};

/// The bytes of a sector.
pub const SECTOR: usize = 512;
/// The words of a sector in a message.
pub const SECTOR_WORDS: usize = SECTOR / 8;

/// What a disk is to do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Do {
    /// Read these sectors.
    Read,
    /// Write them.
    Write,
    /// All that was written before is to be on the disk for certain.
    Flush,
}

/// Where the bytes of some sectors are.
#[derive(PartialEq, Eq, Debug)]
pub enum Data<'a> {
    /// In these words, as many as they are.
    Here(&'a mut [u64]),
    /// In memory that is shared with a client.
    Shared {
        /// Which one of those, in the order in which the driver has them.
        with: usize,
        /// How many bytes after its beginning.
        at: u64,
        /// How many they are. All of them lie in that memory.
        bytes: u32,
    },
}

/// Why it is not done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wrong {
    /// The disk says so. An unknown part of it may be done.
    Failed,
    /// It said what it can't say. As for the next two, it can't be relied
    /// on any more.
    Broken,
    /// It did not answer in time.
    Late,
    /// It asks for a reset.
    Lost,
}

impl Wrong {
    /// Whether the disk can't be relied on any more.
    #[must_use]
    pub const fn is_the_end(self) -> bool {
        !matches!(self, Wrong::Failed)
    }
}

/// A disk, whatever kind it is.
pub trait Drive {
    /// How many sectors it has.
    fn sectors(&self) -> u64;
    /// Whether it can't be written.
    fn is_read_only(&self) -> bool;
    /// Do this with the sectors from this one on: as many as `data` has
    /// room for, which are read into it or written from it, and which the
    /// disk has. No words for a flush.
    ///
    /// A flush that failed is remembered: each after it fails too, until
    /// the disk was reset. What the device could not keep it may forget and
    /// say yes the next time, and whoever asked may not have heard of it,
    /// or somebody else may have asked.
    ///
    /// # Errors
    /// See [`Wrong`]; of what was to be read nothing is good then.
    fn does(&mut self, what: Do, sector: u64, data: Data<'_>) -> Result<(), Wrong>;
}

/// A number of four bytes as a device has it, whatever the processor's
/// order is.
const fn of_device(word: u32) -> u32 {
    u32::from_le(word)
}

/// The lower and the upper half.
const fn halves(word: u64) -> [u32; 2] {
    let [a, b, c, d, e, f, g, h] = word.to_le_bytes();
    [
        u32::from_le_bytes([a, b, c, d]),
        u32::from_le_bytes([e, f, g, h]),
    ]
}

/// The lower and the upper half of four bytes.
const fn shorts(word: u32) -> [u16; 2] {
    let [a, b, c, d] = word.to_le_bytes();
    [u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d])]
}

const fn long([low, high]: [u32; 2]) -> u64 {
    let ([a, b, c, d], [e, f, g, h]) = (low.to_le_bytes(), high.to_le_bytes());
    u64::from_le_bytes([a, b, c, d, e, f, g, h])
}
