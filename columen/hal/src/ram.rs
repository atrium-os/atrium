//! The kernel's memory on a real machine: words by physical address
//! through the direct map, each access checked.
//!
//! The kernel proper reaches memory only through
//! [`columen_core::Mem`]. Here that is the direct map with one rule:
//! an address is memory if the firmware's map called it free at boot,
//! and not otherwise (hardware layer design, decision H-D1). The
//! kernel's image, its stacks and its page tables, the firmware's
//! tables and every device's registers are not in that set, so a
//! wrong link in the kernel's data can read or write none of them:
//! the access is refused and the kernel stops.
//!
//! The firmware's tables are read through a second, read-only view
//! ([`Firmware`]) that reaches everything below the direct map's
//! bound and can write nothing.

use crate::acpi;
use crate::memory::Free;
use columen_core::{Fault, Mem, Phys};

/// Memory by physical address, as the architecture crate gives it:
/// one aligned word at a time through the direct map. The caller of
/// these has made sure the address is one that may be used.
pub trait Words {
    /// Read the word at a physical address, a multiple of 8.
    fn load(&self, at: u64) -> u64;
    /// Write it.
    fn store(&mut self, at: u64, word: u64);
}

/// The kernel's memory: the words of the machine that were free at
/// boot.
#[derive(Clone, Debug)]
pub struct Ram<W> {
    words: W,
    free: Free,
    /// A range that is read and never written again.
    sealed: Option<(u64, u64)>,
}

impl<W: Words> Ram<W> {
    /// Memory that reaches exactly what `free` names. `free` is the
    /// free memory of the map before the kernel took anything of it:
    /// what the kernel took for its objects is memory it reaches too.
    pub const fn new(words: W, free: Free) -> Ram<W> {
        Ram {
            words,
            free,
            sealed: None,
        }
    }

    /// From now on, refuse every store and zeroing that touches
    /// `bytes` bytes at `base`; they are still read. For what the
    /// kernel writes once at boot and then only copies from: its
    /// half of a top table (review finding C-H2-6). One range, and
    /// it is not undone.
    pub const fn seal(&mut self, base: u64, bytes: u64) {
        self.sealed = Some((base, base.saturating_add(bytes)));
    }

    fn writable(&self, at: Phys, words: u64) -> Result<(), Fault> {
        self.check(at, words)?;
        let end = at.raw().saturating_add(words.saturating_mul(8));
        match self.sealed {
            Some((from, to)) if at.raw() < to && from < end => Err(Fault::NoMemory(at)),
            _ => Ok(()),
        }
    }

    fn check(&self, at: Phys, words: u64) -> Result<(), Fault> {
        let bytes = words.checked_mul(8).ok_or(Fault::NoMemory(at))?;
        if at.raw().is_multiple_of(8) && self.free.holds(at.raw(), bytes) {
            Ok(())
        } else {
            Err(Fault::NoMemory(at))
        }
    }
}

impl<W: Words> Mem for Ram<W> {
    fn load(&self, at: Phys) -> Result<u64, Fault> {
        self.check(at, 1)?;
        Ok(self.words.load(at.raw()))
    }

    fn store(&mut self, at: Phys, word: u64) -> Result<(), Fault> {
        self.writable(at, 1)?;
        self.words.store(at.raw(), word);
        Ok(())
    }

    fn zero(&mut self, from: Phys, words: u64) -> Result<(), Fault> {
        if words == 0 {
            return Ok(());
        }
        // The whole range is in one free range, or nothing is written.
        self.writable(from, words)?;
        for n in 0..words {
            let at = n
                .checked_mul(8)
                .and_then(|o| from.raw().checked_add(o))
                .ok_or(Fault::NoMemory(from))?;
            self.words.store(at, 0);
        }
        Ok(())
    }
}

/// The firmware's tables, to read: any byte below the bound of the
/// direct map.
#[derive(Clone, Debug)]
pub struct Firmware<W> {
    words: W,
    bound: u64,
    /// What is mapped, once the memory map has been read.
    mapped: Option<Free>,
}

impl<W: Words> Firmware<W> {
    /// A view of the memory below `bound`.
    pub const fn new(words: W, bound: u64) -> Firmware<W> {
        Firmware {
            words,
            bound,
            mapped: None,
        }
    }

    /// The same, reading only inside `mapped`: the direct map covers
    /// memory and nothing else, so a table the firmware keeps where
    /// its map names no memory is refused, not read.
    pub const fn within(words: W, bound: u64, mapped: Free) -> Firmware<W> {
        Firmware {
            words,
            bound,
            mapped: Some(mapped),
        }
    }
}

impl<W: Words> acpi::Bytes for Firmware<W> {
    fn read(&self, at: u64, into: &mut [u8]) -> Result<(), acpi::Error> {
        let not = acpi::Error::NotMemory(at);
        let len = u64::try_from(into.len()).map_err(|_| not)?;
        let end = at.checked_add(len).ok_or(not)?;
        if end > self.bound {
            return Err(not);
        }
        // Whole words are read, so the words around the bytes count.
        let first = at & !7;
        let last = end.checked_add(7).ok_or(not)? & !7;
        if let Some(mapped) = &self.mapped {
            if len != 0 && !mapped.holds(first, last.saturating_sub(first)) {
                return Err(not);
            }
        }
        let mut place = at;
        for byte in into.iter_mut() {
            let word = self.words.load(place & !7);
            let shift = u32::try_from((place & 7).saturating_mul(8)).map_err(|_| not)?;
            *byte = word
                .checked_shr(shift)
                .and_then(|w| u8::try_from(w & 0xff).ok())
                .ok_or(not)?;
            place = place.checked_add(1).ok_or(not)?;
        }
        Ok(())
    }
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
    use crate::acpi::Bytes;
    use crate::memory::{Region, CONVENTIONAL, WRITE_BACK};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::vec::Vec;

    /// Words anywhere, and a note of every address touched.
    #[derive(Clone, Default)]
    struct Anywhere {
        words: Rc<RefCell<BTreeMap<u64, u64>>>,
        touched: Rc<RefCell<Vec<u64>>>,
    }

    impl Words for Anywhere {
        fn load(&self, at: u64) -> u64 {
            assert_eq!(at % 8, 0);
            self.touched.borrow_mut().push(at);
            self.words
                .borrow()
                .get(&at)
                .copied()
                .unwrap_or(0x5a5a_5a5a_5a5a_5a5a)
        }
        fn store(&mut self, at: u64, word: u64) {
            assert_eq!(at % 8, 0);
            self.touched.borrow_mut().push(at);
            self.words.borrow_mut().insert(at, word);
        }
    }

    fn free() -> Free {
        let ram = |base, bytes| Region {
            base,
            bytes,
            kind: CONVENTIONAL,
            attributes: WRITE_BACK,
        };
        Free::from_map(&[ram(0x10_0000, 0x4000), ram(0x20_0000, 0x1000)]).unwrap()
    }

    fn at(raw: u64) -> Phys {
        Phys::new(raw).unwrap()
    }

    #[test]
    fn memory_that_was_free_is_read_and_written_and_nothing_else_is_touched() {
        let under = Anywhere::default();
        let mut ram = Ram::new(under.clone(), free());
        ram.store(at(0x10_0008), 7).unwrap();
        assert_eq!(ram.load(at(0x10_0008)), Ok(7));
        ram.store(at(0x20_0ff8), 9).unwrap();
        assert_eq!(ram.load(at(0x20_0ff8)), Ok(9));
        under.touched.borrow_mut().clear();
        for bad in [
            0x0f_fff8,
            0x10_4000,
            0x1f_fff8,
            0x20_1000,
            0x10_0004,
            0x8,
            0xfee0_0000,
        ] {
            let Some(p) = Phys::new(bad) else { continue };
            assert_eq!(ram.load(p), Err(Fault::NoMemory(p)), "{bad:x}");
            assert_eq!(ram.store(p, 1), Err(Fault::NoMemory(p)), "{bad:x}");
            assert_eq!(ram.zero(p, 1), Err(Fault::NoMemory(p)), "{bad:x}");
        }
        assert!(
            under.touched.borrow().is_empty(),
            "a refused access touched memory"
        );
    }

    #[test]
    fn zeroing_is_all_of_a_range_or_none_of_it() {
        let under = Anywhere::default();
        let mut ram = Ram::new(under.clone(), free());
        for n in 0..0x800 {
            ram.store(at(0x10_0000 + n * 8), n + 1).unwrap();
        }
        ram.zero(at(0x10_0010), 3).unwrap();
        let words: Vec<u64> = (0..6)
            .map(|n| ram.load(at(0x10_0000 + n * 8)).unwrap())
            .collect();
        assert_eq!(words, [1, 2, 0, 0, 0, 6]);
        // One word too many: nothing is written.
        under.touched.borrow_mut().clear();
        let from = at(0x10_3ff0);
        assert_eq!(ram.zero(from, 3), Err(Fault::NoMemory(from)));
        assert_eq!(ram.zero(from, u64::MAX), Err(Fault::NoMemory(from)));
        assert!(under.touched.borrow().is_empty());
        assert_eq!(ram.zero(from, 2), Ok(()));
        assert_eq!(ram.zero(at(0x8), 0), Ok(()));
        // The whole of a range, to its last word.
        ram.zero(at(0x10_0000), 0x800).unwrap();
        assert_eq!(ram.load(at(0x10_3ff8)), Ok(0));
        assert!(ram.zero(at(0x10_0000), 0x801).is_err());
    }

    #[test]
    fn a_sealed_range_is_read_and_never_written_again() {
        let under = Anywhere::default();
        let mut ram = Ram::new(under.clone(), free());
        ram.store(at(0x10_1000), 5).unwrap();
        ram.store(at(0x10_1ff8), 6).unwrap();
        ram.seal(0x10_1000, 0x1000);
        under.touched.borrow_mut().clear();
        for (from, words) in [
            (0x10_1000, 1),
            (0x10_1ff8, 1),
            (0x10_0ff8, 2),
            (0x10_1ff8, 2),
            (0x10_0000, 0x800),
        ] {
            let p = at(from);
            assert_eq!(ram.zero(p, words), Err(Fault::NoMemory(p)), "{from:x}");
            if words == 1 {
                assert_eq!(ram.store(p, 9), Err(Fault::NoMemory(p)), "{from:x}");
            }
        }
        assert!(under.touched.borrow().is_empty());
        assert_eq!(ram.load(at(0x10_1000)), Ok(5));
        assert_eq!(ram.load(at(0x10_1ff8)), Ok(6));
        // The words before and after it are written as before.
        ram.store(at(0x10_0ff8), 1).unwrap();
        ram.store(at(0x10_2000), 1).unwrap();
        ram.zero(at(0x10_2000), 0x400).unwrap();
    }

    #[test]
    fn once_the_map_is_known_only_what_it_calls_memory_is_read() {
        let under = Anywhere::default();
        let f = Firmware::within(under.clone(), 0x4000_0000, free());
        let mut b = [0u8; 5];
        // Inside, to the last byte of a range and from its first.
        f.read(0x10_3ffb, &mut b).unwrap();
        f.read(0x20_0000, &mut b).unwrap();
        under.touched.borrow_mut().clear();
        for bad in [0x10_3ffc, 0x0f_fffc, 0x30_0000, 0x1f_ffff, 0xfee0_0000] {
            assert_eq!(
                f.read(bad, &mut b),
                Err(acpi::Error::NotMemory(bad)),
                "{bad:x}"
            );
        }
        assert!(under.touched.borrow().is_empty());
    }

    #[test]
    fn the_firmwares_tables_are_read_byte_by_byte_below_the_bound_only() {
        let under = Anywhere::default();
        under.words.borrow_mut().extend([
            (0x1000, 0x0807_0605_0403_0201),
            (0x1008, 0x100f_0e0d_0c0b_0a09),
        ]);
        let f = Firmware::new(under.clone(), 0x2000);
        let mut b = [0u8; 5];
        f.read(0x1005, &mut b).unwrap();
        assert_eq!(b, [6, 7, 8, 9, 10]);
        let mut all = [0u8; 16];
        f.read(0x1000, &mut all).unwrap();
        assert_eq!(all, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        under.touched.borrow_mut().clear();
        assert!(f.read(0x1ffc, &mut b).is_err());
        assert!(f.read(0x2000, &mut b).is_err());
        assert!(f.read(u64::MAX - 2, &mut b).is_err());
        assert!(under.touched.borrow().is_empty());
        assert!(f.read(0x1ffb, &mut b).is_ok());
    }
}
