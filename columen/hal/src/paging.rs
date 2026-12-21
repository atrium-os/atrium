//! The kernel's own page tables: its half of every top table.
//!
//! They are made once, before the kernel runs, and never change
//! afterwards (hardware layer design §4, step 3): the 256 upper
//! entries of the top table made here are what every address space's
//! top table is given. Three things are in them:
//!
//! - the *direct map*: all of physical memory up to a bound, at
//!   [`DIRECT`], in pages of 1 GiB, writable and never executable.
//!   The kernel reaches memory by physical address through it and in
//!   no other way;
//! - the kernel's *image* at the addresses it is linked for, from
//!   [`IMAGE`] up, in pages of 4 KiB, each as its segment says:
//!   nothing both writable and executable;
//! - the boot core's *stack*, below [`STACK_TOP`], with nothing
//!   mapped beneath it, so that running off its end is a fault and
//!   not a write into something else.
//!
//! While the loader hands over there is also memory mapped at its
//! own address in the lower half; the kernel takes that out first of
//! all ([`drop_low`]).
//!
//! No entry made here can be reached from user mode, and none is
//! writable and executable at once. Entry format: Intel SDM volume
//! 3A §4.5, AMD APM volume 2 §5.3.

/// Where the direct map begins: the first address of the upper half.
pub const DIRECT: u64 = 0xffff_8000_0000_0000;
/// Where the kernel's image is linked: the last 2 GiB.
pub const IMAGE: u64 = 0xffff_ffff_8000_0000;
/// The end of the room for the image.
pub const IMAGE_END: u64 = 0xffff_ffff_c000_0000;
/// The address just above the boot core's stack.
pub const STACK_TOP: u64 = 0xffff_ffff_4000_0000;
/// The most memory the direct map covers: 512 GiB for each of 64
/// entries of the top table.
pub const MOST_DIRECT: u64 = 64 << 39;

/// One page, and one page of 1 GiB.
pub const PAGE: u64 = 1 << 12;
/// The size of a page of the direct map.
pub const HUGE: u64 = 1 << 30;

/// Entry bits.
pub mod bit {
    /// The entry is there.
    pub const PRESENT: u64 = 1 << 0;
    /// What it leads to may be written.
    pub const WRITE: u64 = 1 << 1;
    /// User mode may use it. Never set here.
    pub const USER: u64 = 1 << 2;
    /// The entry is a page, not a table (levels 3 and 2).
    pub const LARGE: u64 = 1 << 7;
    /// The translation is kept across a change of address space.
    pub const GLOBAL: u64 = 1 << 8;
    /// What it leads to may not be executed.
    pub const NO_EXECUTE: u64 = 1 << 63;
    /// The address in an entry.
    pub const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
}

/// The memory the tables are built in.
pub trait Pages {
    /// A page nobody else has, all zero: its physical address, a
    /// multiple of 4 KiB. `None` when there are no more.
    fn page(&mut self) -> Option<u64>;
    /// Read the word at a physical address.
    fn load(&self, at: u64) -> Option<u64>;
    /// Write the word at a physical address.
    fn store(&mut self, at: u64, word: u64) -> Option<()>;
}

/// Why the tables could not be made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// No page left, or a table's memory could not be reached.
    NoMemory,
    /// An address is not a multiple of the page size, or is outside
    /// the room it belongs in.
    BadAddress(u64),
    /// Something is mapped there already.
    Taken(u64),
}

/// What may be done through a page of the image.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Use {
    /// Read.
    Read,
    /// Read and written.
    Write,
    /// Read and executed.
    Run,
}

fn index(virt: u64, level: u32) -> u64 {
    // Level 4 is the top: bits 39 to 47.
    let shift = level.saturating_sub(1).saturating_mul(9).saturating_add(12);
    virt.checked_shr(shift).unwrap_or(0) & 0x1ff
}

fn entry_at(table: u64, index: u64) -> Option<u64> {
    table.checked_add(index.checked_mul(8)?)
}

/// The table an entry of `table` leads to, made if it is not there.
fn below(p: &mut impl Pages, table: u64, at: u64, virt: u64) -> Result<u64, Error> {
    let place = entry_at(table, at).ok_or(Error::NoMemory)?;
    let entry = p.load(place).ok_or(Error::NoMemory)?;
    if entry & bit::PRESENT != 0 {
        if entry & bit::LARGE != 0 {
            return Err(Error::Taken(virt));
        }
        return Ok(entry & bit::ADDRESS);
    }
    let new = p.page().ok_or(Error::NoMemory)?;
    // A table entry allows everything; the page's own entry decides.
    p.store(place, new | bit::PRESENT | bit::WRITE)
        .ok_or(Error::NoMemory)?;
    Ok(new)
}

/// A new top table with nothing in it.
///
/// # Errors
/// [`Error::NoMemory`].
pub fn new_root(p: &mut impl Pages) -> Result<u64, Error> {
    p.page().ok_or(Error::NoMemory)
}

/// Map one page of 4 KiB for the kernel, at an address of the image
/// or of the stack.
///
/// # Errors
/// [`Error::BadAddress`] unless both addresses are multiples of the
/// page size and `virt` lies in the last 512 GiB; [`Error::Taken`];
/// [`Error::NoMemory`].
pub fn map_page(p: &mut impl Pages, root: u64, virt: u64, phys: u64, to: Use) -> Result<(), Error> {
    if !virt.is_multiple_of(PAGE) || index(virt, 4) != 511 || virt < 0xffff_ff80_0000_0000 {
        return Err(Error::BadAddress(virt));
    }
    if !phys.is_multiple_of(PAGE) || phys & !bit::ADDRESS != 0 {
        return Err(Error::BadAddress(phys));
    }
    let mut table = root;
    for level in [4, 3, 2] {
        table = below(p, table, index(virt, level), virt)?;
    }
    let place = entry_at(table, index(virt, 1)).ok_or(Error::NoMemory)?;
    if p.load(place).ok_or(Error::NoMemory)? & bit::PRESENT != 0 {
        return Err(Error::Taken(virt));
    }
    let rights = match to {
        Use::Read => bit::NO_EXECUTE,
        Use::Write => bit::WRITE | bit::NO_EXECUTE,
        Use::Run => 0,
    };
    p.store(place, phys | bit::PRESENT | bit::GLOBAL | rights)
        .ok_or(Error::NoMemory)
}

fn huge_pages(bytes: u64) -> Result<u64, Error> {
    if bytes == 0 || bytes > MOST_DIRECT {
        return Err(Error::BadAddress(bytes));
    }
    Ok(bytes.saturating_add(HUGE.saturating_sub(1)) / HUGE)
}

/// Map physical memory from 0 to `bytes`, rounded up to 1 GiB, in
/// pages of 1 GiB from `from` on, with `rights` on each.
fn map_huge(
    p: &mut impl Pages,
    root: u64,
    from: u64,
    bytes: u64,
    rights: u64,
) -> Result<(), Error> {
    for n in 0..huge_pages(bytes)? {
        let phys = n.checked_mul(HUGE).ok_or(Error::BadAddress(bytes))?;
        let virt = from.checked_add(phys).ok_or(Error::BadAddress(bytes))?;
        let table = below(p, root, index(virt, 4), virt)?;
        let place = entry_at(table, index(virt, 3)).ok_or(Error::NoMemory)?;
        if p.load(place).ok_or(Error::NoMemory)? & bit::PRESENT != 0 {
            return Err(Error::Taken(virt));
        }
        p.store(place, phys | bit::PRESENT | bit::LARGE | rights)
            .ok_or(Error::NoMemory)?;
    }
    Ok(())
}

/// The direct map of physical memory below `bytes`.
///
/// # Errors
/// [`Error::BadAddress`] if `bytes` is none or more than
/// [`MOST_DIRECT`]; [`Error::Taken`]; [`Error::NoMemory`].
pub fn map_direct(p: &mut impl Pages, root: u64, bytes: u64) -> Result<(), Error> {
    map_huge(
        p,
        root,
        DIRECT,
        bytes,
        bit::WRITE | bit::GLOBAL | bit::NO_EXECUTE,
    )
}

/// The same memory at its own addresses, for the moment of the
/// hand-over only: the loader's code runs there until it jumps, so
/// these pages are writable and executable, and not global, so that
/// nothing of them stays in a translation cache once they are out.
///
/// # Errors
/// As [`map_direct`].
pub fn map_low(p: &mut impl Pages, root: u64, bytes: u64) -> Result<(), Error> {
    map_huge(p, root, 0, bytes, bit::WRITE)
}

/// Take everything out of the lower half of a top table. The caller
/// reloads the table afterwards.
///
/// # Errors
/// [`Error::NoMemory`] if the table cannot be reached.
pub fn drop_low(p: &mut impl Pages, root: u64) -> Result<(), Error> {
    for i in 0..256 {
        let place = entry_at(root, i).ok_or(Error::NoMemory)?;
        p.store(place, 0).ok_or(Error::NoMemory)?;
    }
    Ok(())
}

/// What an address leads to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Found {
    /// The physical address.
    pub phys: u64,
    /// Whether it may be written.
    pub write: bool,
    /// Whether it may be executed.
    pub run: bool,
    /// Whether user mode may use it.
    pub user: bool,
    /// Whether the translation is global.
    pub global: bool,
    /// The size of the page.
    pub bytes: u64,
}

/// Walk the tables as the processor does. `None` if nothing is
/// mapped at `virt`, or the address is not one the processor takes.
#[must_use]
pub fn walk(p: &impl Pages, root: u64, virt: u64) -> Option<Found> {
    let top = virt >> 47;
    if top != 0 && top != 0x1_ffff {
        return None;
    }
    let (mut table, mut write, mut run, mut user) = (root, true, true, true);
    for level in [4u32, 3, 2, 1] {
        let entry = p.load(entry_at(table, index(virt, level))?)?;
        if entry & bit::PRESENT == 0 {
            return None;
        }
        write &= entry & bit::WRITE != 0;
        run &= entry & bit::NO_EXECUTE == 0;
        user &= entry & bit::USER != 0;
        let bytes = match level {
            3 => HUGE,
            2 => 1 << 21,
            _ => PAGE,
        };
        let leaf = level == 1 || (entry & bit::LARGE != 0 && level != 4);
        if leaf {
            let base = entry & bit::ADDRESS & !bytes.wrapping_sub(1);
            return Some(Found {
                phys: base | virt & bytes.wrapping_sub(1),
                write,
                run,
                user,
                global: entry & bit::GLOBAL != 0,
                bytes,
            });
        }
        table = entry & bit::ADDRESS;
    }
    None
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
    use std::collections::BTreeMap;

    /// Pages handed out from an address on, kept as words.
    struct Arena {
        next: u64,
        left: u32,
        words: BTreeMap<u64, u64>,
    }

    impl Arena {
        fn new(pages: u32) -> Arena {
            Arena {
                next: 0x10_0000,
                left: pages,
                words: BTreeMap::new(),
            }
        }
    }

    impl Pages for Arena {
        fn page(&mut self) -> Option<u64> {
            self.left = self.left.checked_sub(1)?;
            let at = self.next;
            self.next += PAGE;
            for i in 0..512 {
                self.words.insert(at + i * 8, 0);
            }
            Some(at)
        }
        fn load(&self, at: u64) -> Option<u64> {
            self.words.get(&at).copied()
        }
        fn store(&mut self, at: u64, word: u64) -> Option<()> {
            *self.words.get_mut(&at)? = word;
            Some(())
        }
    }

    #[test]
    fn the_direct_map_reaches_every_byte_below_the_bound_and_none_above() {
        let mut a = Arena::new(8);
        let root = new_root(&mut a).unwrap();
        let bytes = 5 * HUGE + 1;
        map_direct(&mut a, root, bytes).unwrap();
        for phys in [0, 1, 0xfff, HUGE - 8, HUGE, 3 * HUGE + 0x1234, 6 * HUGE - 1] {
            let f = walk(&a, root, DIRECT + phys).unwrap();
            assert_eq!(f.phys, phys);
            assert!(f.write && !f.run && !f.user && f.global);
            assert_eq!(f.bytes, HUGE);
        }
        assert_eq!(walk(&a, root, DIRECT + 6 * HUGE), None);
        assert_eq!(walk(&a, root, DIRECT - 1), None);
        // Nothing is in the lower half.
        assert_eq!(walk(&a, root, 0), None);
        assert_eq!(walk(&a, root, 0x10_0000), None);
        // One page for the root and one for the entries: no more.
        assert_eq!(a.left, 6);
    }

    #[test]
    fn the_direct_map_goes_on_into_the_next_entry_of_the_top_table() {
        let mut a = Arena::new(8);
        let root = new_root(&mut a).unwrap();
        map_direct(&mut a, root, 513 * HUGE).unwrap();
        assert_eq!(
            walk(&a, root, DIRECT + 512 * HUGE + 5).unwrap().phys,
            512 * HUGE + 5
        );
        assert_eq!(walk(&a, root, DIRECT + 513 * HUGE), None);
        assert_eq!(a.left, 5);
        let mut a = Arena::new(8);
        let root = new_root(&mut a).unwrap();
        assert_eq!(map_direct(&mut a, root, 0), Err(Error::BadAddress(0)));
        assert_eq!(
            map_direct(&mut a, root, MOST_DIRECT + 1),
            Err(Error::BadAddress(MOST_DIRECT + 1))
        );
    }

    #[test]
    fn the_images_pages_are_each_what_they_were_asked_to_be() {
        let mut a = Arena::new(16);
        let root = new_root(&mut a).unwrap();
        map_page(&mut a, root, IMAGE, 0x20_0000, Use::Run).unwrap();
        map_page(&mut a, root, IMAGE + PAGE, 0x30_1000, Use::Read).unwrap();
        map_page(&mut a, root, IMAGE + 2 * PAGE, 0x40_2000, Use::Write).unwrap();
        map_page(&mut a, root, STACK_TOP - PAGE, 0x50_0000, Use::Write).unwrap();
        let at = |virt| walk(&a, root, virt).unwrap();
        let code = at(IMAGE + 0x10);
        assert_eq!(code.phys, 0x20_0010);
        assert!(code.run && !code.write && !code.user && code.global);
        let read = at(IMAGE + PAGE + 8);
        assert_eq!(read.phys, 0x30_1008);
        assert!(!read.run && !read.write);
        let data = at(IMAGE + 2 * PAGE);
        assert!(!data.run && data.write);
        let stack = at(STACK_TOP - 8);
        assert_eq!(stack.phys, 0x50_0ff8);
        assert!(!stack.run && stack.write);
        // Beneath the stack and beyond the image there is nothing.
        assert_eq!(walk(&a, root, STACK_TOP - PAGE - 8), None);
        assert_eq!(walk(&a, root, STACK_TOP), None);
        assert_eq!(walk(&a, root, IMAGE + 3 * PAGE), None);
        // The same place twice, an address that is no page, one
        // outside the kernel's room, a physical address too large.
        assert_eq!(
            map_page(&mut a, root, IMAGE, 0x60_0000, Use::Read),
            Err(Error::Taken(IMAGE))
        );
        assert_eq!(walk(&a, root, IMAGE).unwrap().phys, 0x20_0000);
        for bad in [IMAGE + 8, 0x1000, DIRECT, 0xffff_ff7f_ffff_f000] {
            assert_eq!(
                map_page(&mut a, root, bad, 0x60_0000, Use::Read),
                Err(Error::BadAddress(bad))
            );
        }
        for bad in [0x60_0008, 1 << 52] {
            assert_eq!(
                map_page(&mut a, root, IMAGE + 8 * PAGE, bad, Use::Read),
                Err(Error::BadAddress(bad))
            );
        }
    }

    /// Whatever is mapped, in the upper half no page is writable and
    /// executable, and none can be used from user mode.
    #[test]
    fn nothing_of_the_kernels_is_writable_code_or_the_users() {
        let mut a = Arena::new(32);
        let root = new_root(&mut a).unwrap();
        map_direct(&mut a, root, 4 * HUGE).unwrap();
        map_low(&mut a, root, 4 * HUGE).unwrap();
        let uses = [Use::Run, Use::Read, Use::Write];
        for i in 0..24u64 {
            let to = uses[(i % 3) as usize];
            map_page(&mut a, root, IMAGE + i * PAGE, 0x20_0000 + i * PAGE, to).unwrap();
        }
        let mut seen = 0;
        let places = (0..4)
            .map(|n| DIRECT + n * HUGE)
            .chain((0..32).map(|i| IMAGE + i * PAGE));
        for virt in places {
            if let Some(f) = walk(&a, root, virt) {
                assert!(!(f.write && f.run), "{virt:x}");
                assert!(!f.user && f.global);
                seen += 1;
            }
        }
        assert_eq!(seen, 4 + 24);
        // No entry at any level is the user's, whatever the levels
        // above it say.
        for (at, entry) in &a.words {
            assert_eq!(entry & bit::USER, 0, "the entry at {at:x}");
        }
        // The lower half is the one place with writable code, and it
        // goes: after that nothing is there, and the upper half is
        // as it was.
        let low = walk(&a, root, 0x7000).unwrap();
        assert!(low.write && low.run && !low.user && !low.global);
        assert_eq!(low.phys, 0x7000);
        let upper: std::vec::Vec<u64> = (256..512).map(|i| a.load(root + i * 8).unwrap()).collect();
        drop_low(&mut a, root).unwrap();
        for virt in [0, 0x7000, HUGE, 4 * HUGE - 1, (1 << 47) - 1] {
            assert_eq!(walk(&a, root, virt), None);
        }
        let after: std::vec::Vec<u64> = (256..512).map(|i| a.load(root + i * 8).unwrap()).collect();
        assert_eq!(upper, after);
        assert_eq!(upper.iter().filter(|e| **e != 0).count(), 2);
    }

    #[test]
    fn running_out_of_pages_is_an_error_and_not_a_half_made_entry_that_is_used() {
        for pages in 0..5 {
            let mut a = Arena::new(pages);
            let made = new_root(&mut a).and_then(|root| {
                map_page(&mut a, root, IMAGE, 0x20_0000, Use::Run)?;
                Ok(root)
            });
            if pages < 4 {
                assert_eq!(made, Err(Error::NoMemory), "{pages}");
            } else {
                assert!(walk(&a, made.unwrap(), IMAGE).is_some());
            }
        }
    }

    #[test]
    fn an_address_the_processor_does_not_take_leads_nowhere() {
        let mut a = Arena::new(8);
        let root = new_root(&mut a).unwrap();
        map_direct(&mut a, root, HUGE).unwrap();
        assert_eq!(walk(&a, root, 0x0000_8000_0000_0000), None);
        assert_eq!(walk(&a, root, 0xfffe_8000_0000_0000), None);
        assert!(walk(&a, root, DIRECT).is_some());
    }
}
