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
use columen_core::{Fault, Mem, Phys, HEADER_BYTES};
use core::cell::{Cell, RefCell};

/// Memory by physical address, as the architecture crate gives it:
/// one aligned word at a time through the direct map. The caller of
/// these has made sure the address is one that may be used.
pub trait Words {
    /// Read the word at a physical address, a multiple of 8.
    fn load(&self, at: u64) -> u64;
    /// Write it.
    fn store(&mut self, at: u64, word: u64);
}

/// How many headers a memory remembers as proved: one for each value
/// of the lowest bits of a header's number.
const PROVED: usize = 16;

/// No header's address: those are multiples of their size.
const NONE: u64 = u64::MAX;

/// The header whose bytes `at` is in.
const fn header_of(at: u64) -> u64 {
    at & !HEADER_BYTES.wrapping_sub(1)
}

const _: () = assert!(HEADER_BYTES.is_power_of_two() && PROVED.is_power_of_two());

/// The kernel's memory: the words of the machine that were free at
/// boot.
#[derive(Clone, Debug)]
pub struct Ram<W> {
    words: W,
    free: Free,
    /// The range of `free` the last access was in, which is looked
    /// at first: one entry of the kernel stays in one or two. Empty
    /// to begin with, and never anything but a range of `free`,
    /// which does not change.
    last: Cell<(u64, u64)>,
    /// The headers whose check word was computed and right since the
    /// kernel's lock was last taken ([`Ram::forget_proved`]), each at
    /// the place its address gives, and [`NONE`] in the others. A
    /// store into a header's bytes takes it out, so what is here is
    /// as it was when it was checked, but for what the kernel did
    /// not write (core spec, decision C-D8).
    proved: [Cell<u64>; PROVED],
    /// A range that is read and never written again.
    sealed: Option<(u64, u64)>,
    /// How many words were zeroed so far, for a test image to tell
    /// a long hold of the lock that was the kernel's work from one
    /// that was not (review finding C-T-11).
    #[cfg(feature = "measure")]
    zeroed: u64,
    /// How many times it was read or written so far, a zeroing
    /// counted once: what the kernel did, whatever time that took
    /// (review finding C-B-15).
    #[cfg(feature = "measure")]
    touched: Cell<u64>,
    /// How many proved headers were forgotten together with all
    /// others, for a test image to say that they are.
    #[cfg(feature = "measure")]
    forgotten: Cell<u64>,
}

impl<W: Words> Ram<W> {
    /// Memory that reaches exactly what `free` names. `free` is the
    /// free memory of the map before the kernel took anything of it:
    /// what the kernel took for its objects is memory it reaches too.
    pub const fn new(words: W, free: Free) -> Ram<W> {
        Ram {
            words,
            free,
            last: Cell::new((0, 0)),
            proved: [const { Cell::new(NONE) }; PROVED],
            sealed: None,
            #[cfg(feature = "measure")]
            zeroed: 0,
            #[cfg(feature = "measure")]
            touched: Cell::new(0),
            #[cfg(feature = "measure")]
            forgotten: Cell::new(0),
        }
    }

    /// How many words this memory has zeroed since boot.
    #[cfg(feature = "measure")]
    pub const fn zeroed(&self) -> u64 {
        self.zeroed
    }

    /// How many proved headers [`Ram::forget_proved`] has forgotten.
    #[cfg(feature = "measure")]
    pub const fn forgotten(&self) -> u64 {
        self.forgotten.get()
    }

    /// How many times this memory was read or written since boot.
    #[cfg(feature = "measure")]
    pub const fn touched(&self) -> u64 {
        self.touched.get()
    }

    /// From now on, refuse every store and zeroing that touches
    /// `bytes` bytes at `base`; they are still read. For what the
    /// kernel writes once at boot and then only copies from: its
    /// half of a top table (review finding C-H2-6). One range, and
    /// it is not undone.
    pub const fn seal(&mut self, base: u64, bytes: u64) {
        self.sealed = Some((base, base.saturating_add(bytes)));
    }

    /// Every header is to be checked again at its next use. Called
    /// whenever the kernel's lock has been taken.
    pub fn forget_proved(&self) {
        for place in &self.proved {
            #[cfg(feature = "measure")]
            if place.get() != NONE {
                self.forgotten.set(self.forgotten.get().wrapping_add(1));
            }
            place.set(NONE);
        }
    }

    /// Where a header at `header` is remembered.
    #[inline]
    fn place_of(&self, header: u64) -> Option<&Cell<u64>> {
        let nth = usize::try_from(header.checked_div(HEADER_BYTES)?).ok()?;
        self.proved.get(nth & PROVED.wrapping_sub(1))
    }

    fn writable(&self, at: Phys, words: u64) -> Result<(), Fault> {
        self.check(at, words)?;
        let end = at.raw().saturating_add(words.saturating_mul(8));
        match self.sealed {
            Some((from, to)) if at.raw() < to && from < end => Err(Fault::NoMemory(at)),
            _ => Ok(()),
        }
    }

    /// [`Free::holds`], which is asked only where the bytes are not
    /// in the range the last ones were in.
    #[inline]
    fn holds(&self, at: u64, bytes: u64) -> bool {
        let (from, to) = self.last.get();
        // How far into the range `at` is, a very large number for one
        // before it, and what is left of the range behind `at`: no
        // sum that could go past the end of a word.
        if at.wrapping_sub(from) < to.wrapping_sub(from)
            && bytes != 0
            && bytes <= to.wrapping_sub(at)
        {
            return true;
        }
        match self.free.range_of(at, bytes) {
            Some(range) => {
                self.last.set(range);
                true
            }
            None => false,
        }
    }

    #[inline]
    fn check(&self, at: Phys, words: u64) -> Result<(), Fault> {
        #[cfg(feature = "measure")]
        self.touched.set(self.touched.get().wrapping_add(1));
        let bytes = words.checked_mul(8).ok_or(Fault::NoMemory(at))?;
        // A `Phys` is a multiple of 8.
        if self.holds(at.raw(), bytes) {
            Ok(())
        } else {
            Err(Fault::NoMemory(at))
        }
    }
}

impl<W: Words> Mem for Ram<W> {
    #[inline]
    fn load(&self, at: Phys) -> Result<u64, Fault> {
        self.check(at, 1)?;
        Ok(self.words.load(at.raw()))
    }

    #[inline]
    fn is_proved(&self, header: Phys) -> bool {
        self.place_of(header.raw())
            .is_some_and(|place| place.get() == header.raw())
    }

    #[inline]
    fn proved(&self, header: Phys) {
        if let Some(place) = self.place_of(header.raw()) {
            place.set(header.raw());
        }
    }

    #[inline]
    fn store(&mut self, at: Phys, word: u64) -> Result<(), Fault> {
        self.writable(at, 1)?;
        let header = header_of(at.raw());
        if let Some(place) = self.place_of(header) {
            if place.get() == header {
                place.set(NONE);
            }
        }
        self.words.store(at.raw(), word);
        Ok(())
    }

    fn zero(&mut self, from: Phys, words: u64) -> Result<(), Fault> {
        if words == 0 {
            return Ok(());
        }
        // The whole range is in one free range, or nothing is written.
        self.writable(from, words)?;
        self.forget_proved();
        #[cfg(feature = "measure")]
        {
            self.zeroed = self.zeroed.wrapping_add(words);
        }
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

/// The words that hold `len` bytes from `at` on: where the first
/// begins and the last ends.
fn words_around(at: u64, len: u64) -> Option<(u64, u64)> {
    let end = at.checked_add(len)?;
    Some((at & !7, end.checked_add(7)? & !7))
}

/// Bytes from `at` on, out of whole words.
fn bytes_of(load: impl Fn(u64) -> u64, at: u64, into: &mut [u8]) -> Result<(), acpi::Error> {
    let not = acpi::Error::NotMemory(at);
    let mut place = at;
    for byte in into.iter_mut() {
        let word = load(place & !7);
        let shift = u32::try_from((place & 7).saturating_mul(8)).map_err(|_| not)?;
        *byte = word
            .checked_shr(shift)
            .and_then(|w| u8::try_from(w & 0xff).ok())
            .ok_or(not)?;
        place = place.checked_add(1).ok_or(not)?;
    }
    Ok(())
}

impl<W: Words> acpi::Bytes for Firmware<W> {
    fn read(&self, at: u64, into: &mut [u8]) -> Result<(), acpi::Error> {
        let not = acpi::Error::NotMemory(at);
        let len = u64::try_from(into.len()).map_err(|_| not)?;
        // Whole words are read, so the words around the bytes count.
        let (first, last) = words_around(at, len).ok_or(not)?;
        if at.checked_add(len).ok_or(not)? > self.bound {
            return Err(not);
        }
        if let Some(mapped) = &self.mapped {
            if len != 0 && !mapped.holds(first, last.saturating_sub(first)) {
                return Err(not);
            }
        }
        bytes_of(|word| self.words.load(word), at, into)
    }
}

/// The firmware's tables where its map names no memory (hardware
/// layer design §5b): what [`Firmware`] refuses is read through a
/// window instead, a page at a time, if `open` lets each page in.
///
/// `open` is asked for every page a read touches, each time, and
/// maps it before it says yes; `through` then reads a word of an
/// opened page by its physical address. A read is from memory or
/// through the window, whole: one that begins in the one and ends in
/// the other is refused.
pub struct Windowed<W, O, T> {
    inside: Firmware<W>,
    open: RefCell<O>,
    through: T,
}

impl<W: Words, O: FnMut(u64) -> bool, T: Fn(u64) -> u64> Windowed<W, O, T> {
    /// `inside` for what is memory, the window for the rest.
    pub const fn new(inside: Firmware<W>, open: O, through: T) -> Windowed<W, O, T> {
        Windowed {
            inside,
            open: RefCell::new(open),
            through,
        }
    }
}

impl<W: Words, O: FnMut(u64) -> bool, T: Fn(u64) -> u64> acpi::Bytes for Windowed<W, O, T> {
    fn read(&self, at: u64, into: &mut [u8]) -> Result<(), acpi::Error> {
        let not = acpi::Error::NotMemory(at);
        if self.inside.read(at, into).is_ok() {
            return Ok(());
        }
        let len = u64::try_from(into.len()).map_err(|_| not)?;
        let (first, last) = words_around(at, len).ok_or(not)?;
        if len == 0 {
            return Err(not);
        }
        // Every page is opened before any word is read.
        let mut open = self.open.try_borrow_mut().map_err(|_| not)?;
        let mut page = first & !(crate::paging::PAGE.wrapping_sub(1));
        while page < last {
            if !open(page) {
                return Err(not);
            }
            page = page.checked_add(crate::paging::PAGE).ok_or(not)?;
        }
        bytes_of(&self.through, at, into)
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

    /// What is memory is read as before and the window is not asked;
    /// what is not is read through the window, every page opened
    /// first; a page that is not let in, or a read that is half in
    /// memory, reads nothing.
    #[test]
    fn what_is_not_memory_is_read_through_the_window_a_page_at_a_time() {
        let under = Anywhere::default();
        under
            .words
            .borrow_mut()
            .insert(0x10_0000, 0x0807_0605_0403_0201);
        let asked = RefCell::new(Vec::new());
        let read = RefCell::new(Vec::new());
        let allowed = 0x50_0000..0x50_3000u64;
        let w = Windowed::new(
            Firmware::within(under.clone(), 1 << 30, free()),
            |page: u64| {
                asked.borrow_mut().push(page);
                allowed.contains(&page)
            },
            |at: u64| {
                assert_eq!(at % 8, 0);
                read.borrow_mut().push(at);
                at
            },
        );
        let mut four = [0u8; 4];
        w.read(0x10_0002, &mut four).unwrap();
        assert_eq!(four, [3, 4, 5, 6]);
        assert!(asked.borrow().is_empty() && read.borrow().is_empty());

        // Across two pages of the window: both asked for, in order,
        // before a word is read; each byte from its own word.
        under.touched.borrow_mut().clear();
        let mut bytes = [0u8; 12];
        w.read(0x50_0ffa, &mut bytes).unwrap();
        assert_eq!(*asked.borrow(), [0x50_0000, 0x50_1000]);
        let word = |at: u64, n: u64| ((at & !7) >> (8 * n)) as u8;
        assert_eq!(bytes[0], word(0x50_0ff8, 2));
        assert_eq!(bytes[6], word(0x50_1000, 0));
        assert_eq!(bytes[11], word(0x50_1000, 5));
        assert!(
            under.touched.borrow().is_empty(),
            "read through the direct map"
        );

        // The third page is the last let in.
        asked.borrow_mut().clear();
        read.borrow_mut().clear();
        assert_eq!(
            w.read(0x50_2ffc, &mut bytes),
            Err(acpi::Error::NotMemory(0x50_2ffc))
        );
        assert_eq!(*asked.borrow(), [0x50_2000, 0x50_3000]);
        assert!(read.borrow().is_empty(), "read before every page was open");

        // Half in memory, half not: the page of memory is asked for
        // like any other, and whoever keeps the window says no.
        asked.borrow_mut().clear();
        assert!(w.read(0x10_3ffc, &mut bytes).is_err());
        assert_eq!(asked.borrow().first(), Some(&0x10_3000));
        assert!(read.borrow().is_empty());
        // Nothing to read is nothing to open.
        asked.borrow_mut().clear();
        assert!(w.read(0x50_0000, &mut []).is_ok());
        assert!(asked.borrow().is_empty());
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

    /// The range the last access was in is looked at first. That
    /// lets in what the range holds and nothing beside it, and hides
    /// no other range, whichever of the two was used last.
    #[test]
    fn the_range_used_last_lets_nothing_else_in() {
        let mut ram = Ram::new(Anywhere::default(), free());
        let ranges = [(0x10_0000u64, 0x4000u64), (0x20_0000, 0x1000)];
        for (from, bytes) in ranges {
            for inside in ranges.map(|(s, _)| s) {
                assert_eq!(ram.store(at(inside), 1), Ok(()));
                ram.load(at(from)).unwrap();
                assert!(ram.load(at(from - 8)).is_err());
                ram.load(at(from)).unwrap();
                assert!(ram.load(at(from + bytes)).is_err());
                ram.load(at(from)).unwrap();
                assert!(ram.zero(at(from), bytes / 8 + 1).is_err());
                assert!(ram.zero(at(from + 8), bytes / 8).is_err());
                assert!(ram.zero(at(from), u64::MAX / 8).is_err());
                assert_eq!(ram.zero(at(from), bytes / 8), Ok(()));
                assert_eq!(ram.load(at(from + bytes - 8)), Ok(0));
            }
        }
    }

    /// A header is remembered as proved until a word of it is
    /// stored, memory is zeroed, or all are forgotten; never for
    /// another header, whether that has the same place or not.
    #[test]
    fn a_proved_header_is_forgotten_with_the_first_store_into_it() {
        let mut ram = Ram::new(Anywhere::default(), free());
        let (from, _) = ram.free.range_of(0x10_0000, 8).unwrap();
        let header = from.next_multiple_of(HEADER_BYTES * PROVED as u64);
        // The same place in the memory of the proved, another address.
        let double = header + HEADER_BYTES * PROVED as u64;
        let beside = header + HEADER_BYTES;
        let known = |ram: &Ram<Anywhere>| [header, beside, double].map(|h| ram.is_proved(at(h)));
        assert_eq!(known(&ram), [false; 3]);
        ram.proved(at(header));
        assert_eq!(known(&ram), [true, false, false]);
        ram.proved(at(double));
        assert_eq!(known(&ram), [false, false, true]);
        ram.proved(at(beside));
        // Reading takes none out, and neither does a store beside.
        for word in 0..HEADER_BYTES / 8 {
            ram.load(at(double + word * 8)).unwrap();
            ram.store(at(header + word * 8), 1).unwrap();
        }
        ram.store(at(double + HEADER_BYTES), 1).unwrap();
        assert_eq!(known(&ram), [false, true, true]);
        for word in 0..HEADER_BYTES / 8 {
            ram.proved(at(header));
            assert_eq!(known(&ram), [true, true, false]);
            ram.store(at(header + word * 8), 1).unwrap();
            assert_eq!(known(&ram), [false, true, false], "word {word}");
        }
        ram.proved(at(header));
        ram.zero(at(header + 8), 1).unwrap();
        assert_eq!(known(&ram), [false; 3]);
        ram.proved(at(header));
        ram.proved(at(beside));
        ram.forget_proved();
        assert_eq!(known(&ram), [false; 3]);
        // A store that is refused changes nothing.
        ram.proved(at(header));
        ram.seal(header, HEADER_BYTES);
        assert!(ram.store(at(header), 1).is_err());
        assert_eq!(known(&ram), [true, false, false]);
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
