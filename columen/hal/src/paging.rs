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
/// The bytes of a large page, the size between.
pub const LARGE: u64 = 1 << 21;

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
    /// The kernel's half is not as it must be at this address.
    Wrong(u64),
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

/// The bytes one entry of a table at `level` stands for.
const fn span(level: u32) -> u64 {
    match level {
        3 => HUGE,
        2 => LARGE,
        _ => PAGE,
    }
}

/// Map physical memory from `base` to `end` at `from + base` on, in
/// the largest pages that begin and end inside it, with `rights` on
/// each. Nothing outside the range is mapped: a page of 1 GiB is used
/// only where a whole one is inside.
fn map_range(
    p: &mut impl Pages,
    root: u64,
    from: u64,
    base: u64,
    end: u64,
    rights: u64,
) -> Result<(), Error> {
    if base >= end || !base.is_multiple_of(PAGE) || !end.is_multiple_of(PAGE) || end > MOST_DIRECT {
        return Err(Error::BadAddress(end));
    }
    let mut phys = base;
    while phys < end {
        let left = end.saturating_sub(phys);
        let level = [3u32, 2, 1]
            .into_iter()
            .find(|l| phys.is_multiple_of(span(*l)) && left >= span(*l))
            .ok_or(Error::BadAddress(phys))?;
        let virt = from.checked_add(phys).ok_or(Error::BadAddress(phys))?;
        let mut table = root;
        for above in [4u32, 3, 2].into_iter().filter(|a| *a > level) {
            table = below(p, table, index(virt, above), virt)?;
        }
        let place = entry_at(table, index(virt, level)).ok_or(Error::NoMemory)?;
        if p.load(place).ok_or(Error::NoMemory)? & bit::PRESENT != 0 {
            return Err(Error::Taken(virt));
        }
        let large = if level > 1 { bit::LARGE } else { 0 };
        p.store(place, phys | bit::PRESENT | large | rights)
            .ok_or(Error::NoMemory)?;
        phys = phys.saturating_add(span(level));
    }
    Ok(())
}

/// The direct map of the physical memory from `base` to `end`, which
/// the caller knows to be memory and not a device's registers
/// ([`crate::memory::Free::mapped`]): writable, global, never run.
///
/// # Errors
/// [`Error::BadAddress`] if the range is empty, not of whole pages
/// or ends above [`MOST_DIRECT`]; [`Error::Taken`];
/// [`Error::NoMemory`].
pub fn map_direct(p: &mut impl Pages, root: u64, base: u64, end: u64) -> Result<(), Error> {
    map_range(
        p,
        root,
        DIRECT,
        base,
        end,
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
pub fn map_low(p: &mut impl Pages, root: u64, base: u64, end: u64) -> Result<(), Error> {
    map_range(p, root, 0, base, end, bit::WRITE)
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

/// The most tables [`check_half`] looks into before it gives up: far
/// more than a direct map of [`MOST_DIRECT`] in 1 GiB pages and an
/// image need, and a bound on tables that point in a circle.
pub const MOST_TABLES: u32 = 1 << 14;

/// What [`check_half`] counted.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Half {
    /// Tables below the top one.
    pub tables: u32,
    /// Pages of any size in the direct map.
    pub direct: u64,
    /// Pages of the image and the stack.
    pub image: u64,
}

fn check_table(
    p: &impl Pages,
    table: u64,
    level: u32,
    virt: u64,
    (write, run): (bool, bool),
    ram: &impl Fn(u64, u64) -> bool,
    seen: &mut Half,
) -> Result<(), Error> {
    for i in 0..512u64 {
        let here = virt
            | i.checked_shl(level.saturating_sub(1).saturating_mul(9).saturating_add(12))
                .unwrap_or(0);
        let wrong = Error::Wrong(here);
        let entry = entry_at(table, i).and_then(|at| p.load(at)).ok_or(wrong)?;
        if entry & bit::PRESENT == 0 {
            continue;
        }
        if entry & bit::USER != 0 {
            return Err(wrong);
        }
        let write = write && entry & bit::WRITE != 0;
        let run = run && entry & bit::NO_EXECUTE == 0;
        let phys = entry & bit::ADDRESS;
        let leaf = level == 1 || entry & bit::LARGE != 0;
        if !leaf {
            seen.tables = seen.tables.saturating_add(1);
            if seen.tables > MOST_TABLES {
                return Err(wrong);
            }
            check_table(
                p,
                phys,
                level.saturating_sub(1),
                here,
                (write, run),
                ram,
                seen,
            )?;
            continue;
        }
        let direct = (DIRECT..DIRECT.saturating_add(MOST_DIRECT)).contains(&here);
        let image = here >= STACK_TOP.saturating_sub(HUGE) && level == 1;
        // Global, never both written and run; the direct map is
        // never run, is memory, and is each address at its own
        // place; nothing is anywhere else.
        if level == 4
            || entry & bit::GLOBAL == 0
            || (write && run)
            || !(direct || image)
            || (direct
                && (run || here.checked_sub(DIRECT) != Some(phys) || !ram(phys, span(level))))
        {
            return Err(wrong);
        }
        if direct {
            seen.direct = seen.direct.saturating_add(1);
        } else {
            seen.image = seen.image.saturating_add(1);
        }
    }
    Ok(())
}

/// Look at every entry of the kernel's half of a top table, as the
/// kernel does once before it relies on tables the loader built
/// (review finding C-H2-7): no entry at any level is the user's;
/// every page is global; none is both written and run; the direct
/// map is never run, maps each address of memory at its own place
/// and covers only what `ram` says is memory; and nothing is mapped
/// outside the direct map and the last four gigabytes, where
/// the image and the stack are in pages of 4 KiB.
///
/// # Errors
/// [`Error::Wrong`] with the first address that is not so, or that
/// cannot be looked at.
pub fn check_half(
    p: &impl Pages,
    root: u64,
    ram: impl Fn(u64, u64) -> bool,
) -> Result<Half, Error> {
    let mut seen = Half::default();
    for i in 256..512u64 {
        let virt = 0xffff_0000_0000_0000 | i.checked_shl(39).unwrap_or(0);
        let wrong = Error::Wrong(virt);
        let entry = entry_at(root, i).and_then(|at| p.load(at)).ok_or(wrong)?;
        if entry & bit::PRESENT == 0 {
            continue;
        }
        if entry & (bit::USER | bit::LARGE) != 0 {
            return Err(wrong);
        }
        seen.tables = seen.tables.saturating_add(1);
        check_table(
            p,
            entry & bit::ADDRESS,
            3,
            virt,
            (entry & bit::WRITE != 0, entry & bit::NO_EXECUTE == 0),
            &ram,
            &mut seen,
        )?;
    }
    Ok(seen)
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
            2 => LARGE,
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
        let bytes = 6 * HUGE;
        map_direct(&mut a, root, 0, bytes).unwrap();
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

    /// A range that begins and ends inside pages of every size is
    /// mapped to its last byte and not one byte beyond, in the
    /// largest pages that fit.
    #[test]
    fn a_range_of_memory_is_mapped_whole_and_nothing_beside_it() {
        let mut a = Arena::new(16);
        let root = new_root(&mut a).unwrap();
        let (base, end) = (HUGE - LARGE - 3 * PAGE, 2 * HUGE + LARGE + 2 * PAGE);
        map_direct(&mut a, root, base, end).unwrap();
        let size_in =
            |a: &Arena, phys: u64| walk(a, root, DIRECT + phys).map(|f| (f.phys, f.bytes));
        let size = |phys: u64| size_in(&a, phys);
        assert_eq!(size(base - 1), None);
        assert_eq!(size(base), Some((base, PAGE)));
        assert_eq!(size(HUGE - LARGE - 1), Some((HUGE - LARGE - 1, PAGE)));
        assert_eq!(size(HUGE - LARGE), Some((HUGE - LARGE, LARGE)));
        assert_eq!(size(HUGE + 5), Some((HUGE + 5, HUGE)));
        assert_eq!(size(2 * HUGE), Some((2 * HUGE, LARGE)));
        assert_eq!(size(end - 1), Some((end - 1, PAGE)));
        assert_eq!(size(end), None);
        assert_eq!(size(0), None);
        for phys in [base, HUGE, end - PAGE] {
            let f = walk(&a, root, DIRECT + phys).unwrap();
            assert!(f.write && !f.run && !f.user && f.global);
        }
        // A second range beside it, and one over it.
        map_direct(&mut a, root, end + PAGE, end + 2 * PAGE).unwrap();
        assert_eq!(size_in(&a, end), None);
        assert_eq!(
            map_direct(&mut a, root, end - PAGE, end + PAGE),
            Err(Error::Taken(DIRECT + end - PAGE))
        );
        for (base, end) in [
            (PAGE, PAGE),
            (2 * PAGE, PAGE),
            (PAGE + 8, 2 * PAGE),
            (0, PAGE + 1),
        ] {
            assert_eq!(
                map_direct(&mut a, root, base, end),
                Err(Error::BadAddress(end))
            );
        }
    }

    /// The loader's tables as the kernel will accept them, and each
    /// way they could be otherwise.
    #[test]
    fn the_kernels_half_is_looked_at_entry_by_entry() {
        let build = || {
            let mut a = Arena::new(64);
            let root = new_root(&mut a).unwrap();
            map_direct(&mut a, root, 0, 0xa_0000).unwrap();
            map_direct(&mut a, root, 0x10_0000, HUGE + LARGE).unwrap();
            map_low(&mut a, root, 0, HUGE).unwrap();
            for (i, to) in [Use::Run, Use::Read, Use::Write].into_iter().enumerate() {
                let i = i as u64;
                map_page(&mut a, root, IMAGE + i * PAGE, 0x20_0000 + i * PAGE, to).unwrap();
            }
            map_page(&mut a, root, STACK_TOP - PAGE, 0x30_0000, Use::Write).unwrap();
            (a, root)
        };
        let ram = |base: u64, bytes: u64| {
            (base + bytes <= 0xa_0000) || (base >= 0x10_0000 && base + bytes <= HUGE + LARGE)
        };
        let (a, root) = build();
        let half = check_half(&a, root, ram).unwrap();
        assert_eq!(half.image, 4);
        // 160 pages, then 256 pages to 2 MiB, 511 large pages, one large page.
        assert_eq!(half.direct, 160 + 256 + 511 + 1);
        assert!(half.tables >= 6);

        // The place of the entry an address ends at, at a level.
        let place = |a: &Arena, root: u64, virt: u64, level: u32| {
            let mut table = root;
            for l in ((level + 1)..=4).rev() {
                table = a.load(table + index(virt, l) * 8).unwrap() & bit::ADDRESS;
            }
            table + index(virt, level) * 8
        };
        type Change = (u64, u32, fn(u64) -> u64);
        let changes: [Change; 12] = [
            // The user's, at the leaf and at each level above.
            (IMAGE, 1, |e| e | bit::USER),
            (IMAGE, 2, |e| e | bit::USER),
            (IMAGE, 3, |e| e | bit::USER),
            (IMAGE, 4, |e| e | bit::USER),
            (DIRECT + HUGE, 3, |e| e | bit::USER),
            // Not global.
            (IMAGE + PAGE, 1, |e| e & !bit::GLOBAL),
            // Written and run: the code made writable, the stack and
            // the direct map made code.
            (IMAGE, 1, |e| e | bit::WRITE),
            (STACK_TOP - PAGE, 1, |e| e & !bit::NO_EXECUTE),
            (DIRECT + 0x20_0000, 2, |e| e & !bit::NO_EXECUTE),
            // The direct map at another place, and a read-only page
            // of it that may be run.
            (DIRECT + 0x20_0000, 2, |e| e + LARGE),
            (DIRECT + 0x1000, 1, |e| e & !(bit::NO_EXECUTE | bit::WRITE)),
            // A large page where the image's pages are.
            (IMAGE, 2, |_| {
                0x20_0000 | bit::PRESENT | bit::LARGE | bit::GLOBAL | bit::NO_EXECUTE
            }),
        ];
        for (n, (virt, level, change)) in changes.into_iter().enumerate() {
            let (mut a, root) = build();
            let at = place(&a, root, virt, level);
            let entry = a.load(at).unwrap();
            a.store(at, change(entry)).unwrap();
            assert!(
                matches!(check_half(&a, root, ram), Err(Error::Wrong(_))),
                "change {n} passed"
            );
        }
        // Memory the map does not call memory, whatever the size of
        // the page that covers it.
        let (a, root) = build();
        let less = |base: u64, bytes: u64| ram(base, bytes) && base + bytes <= HUGE;
        assert_eq!(check_half(&a, root, less), Err(Error::Wrong(DIRECT + HUGE)));
        // Something mapped where nothing of the kernel's is.
        let (mut a, root) = build();
        let stray = a.load(root + 256 * 8).unwrap();
        a.store(root + 400 * 8, stray).unwrap();
        assert!(matches!(check_half(&a, root, ram), Err(Error::Wrong(_))));
        // A table that is not memory, and tables in a circle.
        let (mut a, root) = build();
        a.store(root + 511 * 8, 0x7000_0000 | bit::PRESENT | bit::WRITE)
            .unwrap();
        assert!(matches!(check_half(&a, root, ram), Err(Error::Wrong(_))));
        let (mut a, root) = build();
        let top = a.load(root + 511 * 8).unwrap() & bit::ADDRESS;
        for i in 0..512 {
            a.store(top + i * 8, top | bit::PRESENT | bit::WRITE)
                .unwrap();
        }
        assert!(matches!(check_half(&a, root, ram), Err(Error::Wrong(_))));
        // The lower half is not this check's: it is as the loader
        // left it, and the kernel takes it out.
        let (a, root) = build();
        assert!(walk(&a, root, 0x7000).is_some());
    }

    #[test]
    fn the_direct_map_goes_on_into_the_next_entry_of_the_top_table() {
        let mut a = Arena::new(8);
        let root = new_root(&mut a).unwrap();
        map_direct(&mut a, root, 0, 513 * HUGE).unwrap();
        assert_eq!(
            walk(&a, root, DIRECT + 512 * HUGE + 5).unwrap().phys,
            512 * HUGE + 5
        );
        assert_eq!(walk(&a, root, DIRECT + 513 * HUGE), None);
        assert_eq!(a.left, 5);
        let mut a = Arena::new(8);
        let root = new_root(&mut a).unwrap();
        assert_eq!(map_direct(&mut a, root, 0, 0), Err(Error::BadAddress(0)));
        assert_eq!(
            map_direct(&mut a, root, 0, MOST_DIRECT + 1),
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
        map_direct(&mut a, root, 0, 4 * HUGE).unwrap();
        map_low(&mut a, root, 0, 4 * HUGE).unwrap();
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
        map_direct(&mut a, root, 0, HUGE).unwrap();
        assert_eq!(walk(&a, root, 0x0000_8000_0000_0000), None);
        assert_eq!(walk(&a, root, 0xfffe_8000_0000_0000), None);
        assert!(walk(&a, root, DIRECT).is_some());
    }
}
