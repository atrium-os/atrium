//! What the loader hands the kernel: a few words in memory, read as
//! any input from outside.
//!
//! The loader decides nothing (review finding C-H1-4). It passes on
//! the firmware's memory map as the firmware gave it, where the ACPI
//! tables begin, the page tables it made from [`crate::x86_64::paging`], and
//! random bytes if the firmware had any. The kernel reads all of it
//! through the direct map with the checks here, and stops if one
//! fails.
//!
//! This is not the boot information the root task gets; that is made
//! by the kernel from what it decided.

use crate::acpi::Bytes;
use crate::memory::Region;
use crate::x86_64::paging::{HUGE, MOST_DIRECT, PAGE};

/// The first word: "COLUMEN1".
pub const MAGIC: u64 = u64::from_le_bytes(*b"COLUMEN1");
/// The version of the layout. A kernel runs only with a loader of
/// its own version: the two are built together.
pub const VERSION: u64 = 2;
/// How many words the hand-over is.
pub const WORDS: usize = 19;
/// How many words one entry of the memory map is.
pub const ENTRY_WORDS: u64 = 4;
/// The most bytes the root task's file may have.
pub const MOST_TASK: u64 = 16 << 20;
/// The most entries a memory map may have.
pub const MAX_ENTRIES: u64 = 4096;

/// Why a hand-over is refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// The words cannot be read.
    NotMemory,
    /// Not a hand-over of this version.
    NotOurs,
    /// The field with this number is not as it must be.
    BadField(usize),
}

/// What the loader hands over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Handover {
    /// Where the memory map is: [`ENTRY_WORDS`] words for each entry
    /// (base, bytes, type, attributes).
    pub map: u64,
    /// How many entries it has.
    pub entries: u64,
    /// Where the ACPI root pointer is.
    pub acpi_root: u64,
    /// The top table the kernel was entered on.
    pub root_table: u64,
    /// How many bytes of physical memory the direct map covers: a
    /// multiple of 1 GiB.
    pub direct: u64,
    /// Random words for the kernel's own key.
    pub kernel_seed: [u64; 4],
    /// Random words for the root task, which are not the kernel's and
    /// not made from them.
    pub task_seed: [u64; 4],
    /// Whether the firmware gave the random words. If not they are
    /// zero and the kernel has only the processor's.
    pub seeded: bool,
    /// Where the file of the root task is, in whole pages of memory
    /// that the map calls the loader's; 0 with no bytes if the loader
    /// carries none.
    pub task: u64,
    /// How many bytes the file has.
    pub task_bytes: u64,
}

impl Handover {
    /// The words to hand over.
    #[must_use]
    pub const fn words(&self) -> [u64; WORDS] {
        [
            MAGIC,
            VERSION,
            self.map,
            self.entries,
            self.acpi_root,
            self.root_table,
            self.direct,
            self.kernel_seed[0],
            self.kernel_seed[1],
            self.kernel_seed[2],
            self.kernel_seed[3],
            self.task_seed[0],
            self.task_seed[1],
            self.task_seed[2],
            self.task_seed[3],
            if self.seeded { 1 } else { 0 },
            self.task,
            self.task_bytes,
            // The last word is the first again, the other way round:
            // a hand-over cut short is not one.
            !MAGIC,
        ]
    }

    /// Read a hand-over at a physical address, and its whole map
    /// once, so that what cannot be read is found now.
    ///
    /// # Errors
    /// Every [`Error`]; nothing is then known.
    pub fn read(mem: &impl Bytes, at: u64) -> Result<Handover, Error> {
        let word = |n: usize| -> Result<u64, Error> {
            let place = u64::try_from(n)
                .ok()
                .and_then(|n| n.checked_mul(8))
                .and_then(|o| at.checked_add(o))
                .ok_or(Error::NotMemory)?;
            let mut b = [0u8; 8];
            mem.read(place, &mut b).map_err(|_| Error::NotMemory)?;
            Ok(u64::from_le_bytes(b))
        };
        if !at.is_multiple_of(8) {
            return Err(Error::NotMemory);
        }
        if word(0)? != MAGIC || word(1)? != VERSION || word(18)? != !MAGIC {
            return Err(Error::NotOurs);
        }
        let h = Handover {
            map: word(2)?,
            entries: word(3)?,
            acpi_root: word(4)?,
            root_table: word(5)?,
            direct: word(6)?,
            kernel_seed: [word(7)?, word(8)?, word(9)?, word(10)?],
            task_seed: [word(11)?, word(12)?, word(13)?, word(14)?],
            seeded: match word(15)? {
                0 => false,
                1 => true,
                _ => return Err(Error::BadField(15)),
            },
            task: word(16)?,
            task_bytes: word(17)?,
        };
        if h.direct == 0 || !h.direct.is_multiple_of(HUGE) || h.direct > MOST_DIRECT {
            return Err(Error::BadField(6));
        }
        // Everything named lies where the direct map reaches.
        let within =
            |base: u64, bytes: u64| base.checked_add(bytes).is_some_and(|end| end <= h.direct);
        let map_bytes = h
            .entries
            .checked_mul(ENTRY_WORDS.saturating_mul(8))
            .ok_or(Error::BadField(3))?;
        if h.entries == 0 || h.entries > MAX_ENTRIES {
            return Err(Error::BadField(3));
        }
        if h.map == 0 || !h.map.is_multiple_of(8) || !within(h.map, map_bytes) {
            return Err(Error::BadField(2));
        }
        if h.acpi_root == 0 || !within(h.acpi_root, 36) {
            return Err(Error::BadField(4));
        }
        if h.root_table == 0 || !h.root_table.is_multiple_of(PAGE) || !within(h.root_table, PAGE) {
            return Err(Error::BadField(5));
        }
        if !h.seeded && (h.kernel_seed != [0; 4] || h.task_seed != [0; 4]) {
            return Err(Error::BadField(15));
        }
        if h.seeded && h.kernel_seed == h.task_seed {
            return Err(Error::BadField(11));
        }
        // The root task's file: none at all, or bytes that begin on a
        // page and lie where the direct map reaches.
        let no_task = h.task == 0 && h.task_bytes == 0;
        let a_task = h.task != 0
            && h.task.is_multiple_of(PAGE)
            && (1..=MOST_TASK).contains(&h.task_bytes)
            && within(h.task, h.task_bytes);
        if !no_task && !a_task {
            return Err(Error::BadField(16));
        }
        for n in 0..h.entries {
            h.entry(mem, n).ok_or(Error::NotMemory)?;
        }
        Ok(h)
    }

    fn entry(&self, mem: &impl Bytes, n: u64) -> Option<Region> {
        if n >= self.entries {
            return None;
        }
        let at = n
            .checked_mul(ENTRY_WORDS.saturating_mul(8))
            .and_then(|o| self.map.checked_add(o))?;
        let mut b = [0u8; 32];
        mem.read(at, &mut b).ok()?;
        let word = |i: usize| {
            let from = i.checked_mul(8)?;
            let bytes = b.get(from..from.checked_add(8)?)?;
            Some(u64::from_le_bytes(<[u8; 8]>::try_from(bytes).ok()?))
        };
        Some(Region {
            base: word(0)?,
            bytes: word(1)?,
            // A type too large to be one is a type nobody knows,
            // which is not free.
            kind: u32::try_from(word(2)?).unwrap_or(u32::MAX),
            attributes: word(3)?,
        })
    }

    /// The memory map. An entry that can no longer be read comes out
    /// as one that covers everything and is not free, so that nothing
    /// is taken for free by mistake.
    pub fn regions<'a, B: Bytes>(
        &'a self,
        mem: &'a B,
    ) -> impl Iterator<Item = Region> + Clone + 'a {
        (0..self.entries).map(move |n| {
            self.entry(mem, n).unwrap_or(Region {
                base: 0,
                bytes: u64::MAX,
                kind: u32::MAX,
                attributes: 0,
            })
        })
    }
}

/// The words of one entry of the memory map, for the loader.
#[must_use]
pub fn entry_words(r: &Region) -> [u64; 4] {
    [r.base, r.bytes, u64::from(r.kind), r.attributes]
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use crate::acpi;
    use crate::memory::{Free, CONVENTIONAL, WRITE_BACK};
    use std::vec;
    use std::vec::Vec;

    /// Memory from an address on; the rest is not memory.
    struct Ram {
        base: u64,
        bytes: Vec<u8>,
    }

    impl Bytes for Ram {
        fn read(&self, at: u64, into: &mut [u8]) -> Result<(), acpi::Error> {
            let from = at
                .checked_sub(self.base)
                .ok_or(acpi::Error::NotMemory(at))? as usize;
            let b = self
                .bytes
                .get(from..from + into.len())
                .ok_or(acpi::Error::NotMemory(at))?;
            into.copy_from_slice(b);
            Ok(())
        }
    }

    const BASE: u64 = 0x10_0000;
    const MAP: u64 = BASE + 0x400;

    fn regions() -> Vec<Region> {
        vec![
            Region {
                base: 0x20_0000,
                bytes: 0x40_0000,
                kind: CONVENTIONAL,
                attributes: WRITE_BACK,
            },
            Region {
                base: 0x30_0000,
                bytes: 0x1000,
                kind: 2,
                attributes: WRITE_BACK,
            },
            Region {
                base: 0xfee0_0000,
                bytes: 0x1000,
                kind: 11,
                attributes: 1 << 63,
            },
        ]
    }

    fn good() -> Handover {
        Handover {
            map: MAP,
            entries: 3,
            acpi_root: 0xe_0000,
            root_table: 0x7_0000,
            direct: 4 * HUGE,
            kernel_seed: [1, 2, 3, 4],
            task_seed: [5, 6, 7, 8],
            seeded: true,
            task: 0x50_0000,
            task_bytes: 0x1234,
        }
    }

    fn ram(h: &Handover, map: &[Region]) -> Ram {
        let mut bytes = vec![0u8; 0x800];
        for (i, w) in h.words().iter().enumerate() {
            bytes[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        for (n, r) in map.iter().enumerate() {
            for (i, w) in entry_words(r).iter().enumerate() {
                let at = 0x400 + n * 32 + i * 8;
                bytes[at..at + 8].copy_from_slice(&w.to_le_bytes());
            }
        }
        Ram { base: BASE, bytes }
    }

    #[test]
    fn what_is_handed_over_is_what_is_read() {
        let (h, map) = (good(), regions());
        let mem = ram(&h, &map);
        let read = Handover::read(&mem, BASE).unwrap();
        assert_eq!(read, h);
        assert_eq!(read.regions(&mem).collect::<Vec<_>>(), map);
        // And the free memory it describes is the first entry less
        // the second.
        let free = Free::from_regions(read.regions(&mem)).unwrap();
        assert_eq!(
            free.ranges().collect::<Vec<_>>(),
            [(0x20_0000, 0x30_0000), (0x30_1000, 0x60_0000)]
        );
    }

    #[test]
    fn each_field_that_is_not_as_it_must_be_refuses_the_hand_over() {
        let map = regions();
        let refused = |change: &dyn Fn(&mut Handover)| {
            let mut h = good();
            change(&mut h);
            Handover::read(&ram(&h, &map), BASE)
        };
        assert!(refused(&|_| {}).is_ok());
        type Change<'a> = &'a dyn Fn(&mut Handover);
        let cases: [(Change<'_>, Error); 25] = [
            (&|h| h.direct = 0, Error::BadField(6)),
            (&|h| h.direct = HUGE + PAGE, Error::BadField(6)),
            (&|h| h.direct = MOST_DIRECT + HUGE, Error::BadField(6)),
            (&|h| h.entries = 0, Error::BadField(3)),
            (&|h| h.entries = MAX_ENTRIES + 1, Error::BadField(3)),
            (&|h| h.entries = u64::MAX, Error::BadField(3)),
            (&|h| h.map = 0, Error::BadField(2)),
            (&|h| h.map = MAP + 4, Error::BadField(2)),
            (&|h| h.map = 4 * HUGE - 32, Error::BadField(2)),
            (&|h| h.acpi_root = 0, Error::BadField(4)),
            (&|h| h.acpi_root = 4 * HUGE - 35, Error::BadField(4)),
            (&|h| h.root_table = 0, Error::BadField(5)),
            (&|h| h.root_table = 0x7_0008, Error::BadField(5)),
            (&|h| h.root_table = 4 * HUGE, Error::BadField(5)),
            (&|h| h.seeded = false, Error::BadField(15)),
            (&|h| h.task_seed = h.kernel_seed, Error::BadField(11)),
            // The root task's file: an address with no bytes, bytes
            // with no address, an address inside a page, more bytes
            // than a file may have, bytes beyond the direct map.
            (&|h| h.task_bytes = 0, Error::BadField(16)),
            (&|h| h.task = 0, Error::BadField(16)),
            (&|h| h.task = 0x50_0008, Error::BadField(16)),
            (&|h| h.task_bytes = MOST_TASK + 1, Error::BadField(16)),
            (&|h| h.task_bytes = u64::MAX, Error::BadField(16)),
            (&|h| h.task = 4 * HUGE - PAGE, Error::BadField(16)),
            (&|h| h.task = 4 * HUGE, Error::BadField(16)),
            (&|h| h.task = !(PAGE - 1), Error::BadField(16)),
            // A map that is where the direct map reaches and is not
            // memory.
            (&|h| h.map = BASE + 0x7f0, Error::NotMemory),
        ];
        for (n, (change, error)) in cases.iter().enumerate() {
            assert_eq!(refused(change), Err(*error), "case {n}");
        }
        let unseeded = refused(&|h| {
            h.seeded = false;
            h.kernel_seed = [0; 4];
            h.task_seed = [0; 4];
        });
        assert!(unseeded.is_ok_and(|h| !h.seeded));
        // No file at all, the most bytes, and bytes up to the end of
        // the direct map.
        let none = refused(&|h| (h.task, h.task_bytes) = (0, 0));
        assert!(none.is_ok_and(|h| h.task == 0 && h.task_bytes == 0));
        assert!(refused(&|h| h.task_bytes = MOST_TASK).is_ok());
        assert!(refused(&|h| (h.task, h.task_bytes) = (4 * HUGE - PAGE, PAGE)).is_ok());
        // Either half alone is refused as well.
        for kernels in [true, false] {
            let half = refused(&|h| {
                h.seeded = false;
                h.kernel_seed = if kernels { [1, 0, 0, 0] } else { [0; 4] };
                h.task_seed = if kernels { [0; 4] } else { [0, 0, 0, 1] };
            });
            assert_eq!(half, Err(Error::BadField(15)));
        }
    }

    #[test]
    fn words_that_are_not_a_hand_over_are_refused() {
        let (h, map) = (good(), regions());
        for (word, error) in [
            (0, Error::NotOurs),
            (1, Error::NotOurs),
            (18, Error::NotOurs),
            (15, Error::BadField(15)),
        ] {
            let mut mem = ram(&h, &map);
            mem.bytes[word * 8] ^= 0x40;
            assert_eq!(Handover::read(&mem, BASE), Err(error), "{word}");
        }
        let mem = ram(&h, &map);
        assert_eq!(Handover::read(&mem, BASE + 4), Err(Error::NotMemory));
        assert_eq!(Handover::read(&mem, BASE - 8), Err(Error::NotMemory));
        assert_eq!(Handover::read(&mem, u64::MAX - 7), Err(Error::NotMemory));
        // Cut short: the last words are not memory.
        let mut short = ram(&h, &map);
        short.bytes.truncate(18 * 8);
        assert_eq!(Handover::read(&short, BASE), Err(Error::NotMemory));
    }

    /// An entry that was read once and cannot be read again is not
    /// lost: it takes everything with it.
    #[test]
    fn an_entry_that_cannot_be_read_again_frees_nothing() {
        let (h, map) = (good(), regions());
        let mem = ram(&h, &map);
        let read = Handover::read(&mem, BASE).unwrap();
        let mut gone = ram(&h, &map);
        gone.bytes.truncate(0x400 + 2 * 32);
        let seen: Vec<Region> = read.regions(&gone).collect();
        assert_eq!(seen[..2], map[..2]);
        assert!(!seen[2].free() && seen[2].bytes == u64::MAX);
        let free = Free::from_regions(read.regions(&gone)).unwrap();
        assert_eq!(free.bytes(), 0);
    }

    #[test]
    fn a_type_too_large_to_be_one_is_not_free() {
        let (h, mut map) = (good(), regions());
        let mem = {
            map[0].kind = CONVENTIONAL;
            let mut mem = ram(&h, &map);
            // The upper half of the type word of the first entry.
            mem.bytes[0x400 + 16 + 4] = 1;
            mem
        };
        let read = Handover::read(&mem, BASE).unwrap();
        let first = read.regions(&mem).next().unwrap();
        assert_eq!(first.kind, u32::MAX);
        assert!(!first.free());
    }
}
