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
/// Where the firmware's tables are read while the kernel boots, if
/// the firmware keeps them where its map names no memory: physical
/// address `a` at `WINDOW + a`, a page at a time, read-only
/// ([`map_window`]). Nothing is there once the boot has read them.
pub const WINDOW: u64 = 0xffff_c000_0000_0000;
/// Physical memory that is never read through the window.
pub const WINDOW_NEVER: (u64, u64) = (0xfec0_0000, 0x1_0000_0000);

/// Where the kernel reaches the registers it drives itself and no
/// one else may: physical address `a` at `DEVICES + a`, written and
/// read, never run, never cached ([`map_devices`]). It lies between
/// the direct map and the window, is made once while the kernel
/// boots, before any other top table is copied from this one, and is
/// never dropped or changed.
pub const DEVICES: u64 = 0xffff_a000_0000_0000;
/// The addresses that have a place there: as many as the direct map
/// covers.
pub const MOST_DEVICES: u64 = MOST_DIRECT;

/// Where the kernel maps what it makes itself after the loader: the
/// stacks of each core with unmapped pages between them, and the
/// interrupt table. One gigabyte, below the stack the loader made.
/// Nothing here is ever run.
pub const OWN: u64 = 0xffff_fffe_c000_0000;
/// The bytes of [`OWN`] each core has.
pub const OWN_EACH: u64 = 32 * PAGE;
/// The most cores that have room there.
pub const MOST_CORES: u64 = 256;
/// Where the interrupt table is mapped, read-only.
pub const INTERRUPT_TABLE: u64 = OWN + MOST_CORES * OWN_EACH;
/// The page after it: the word a core claims to stop the machine,
/// and who is told ([`crate::stopping::Stopping`], which all zeros
/// are). Every core finds it here with nothing else in hand; the
/// kernel's image has no part that is written.
pub const STOPPING: u64 = INTERRUPT_TABLE + PAGE;
/// The pages of a core's stack for calls and traps from user mode
/// (16 KiB, review finding C48-3), and of each stack of its own.
pub const CALL_PAGES: u64 = 4;
/// See [`CALL_PAGES`].
pub const OWN_STACK_PAGES: u64 = 2;
/// How many stacks of their own a core has: the non-maskable
/// interrupt's, the double fault's, the machine check's, the debug
/// exception's.
pub const OWN_STACKS: usize = 4;
/// The pages of memory one core's stacks take.
pub const STACK_PAGES: u64 = CALL_PAGES + 4 * OWN_STACK_PAGES;
/// The bytes at the top of a call stack that no frame uses: the
/// last word is the kernel image's own (where what a trap works on
/// is), and the stack stays a multiple of 16 bytes below it.
pub const KEPT_ABOVE: u64 = 16;
/// What every word of a call stack holds before it is first used, so
/// that a test image can say how deep the stack was used.
pub const STACK_FILL: u64 = 0x5ca1_ab1e_5ca1_ab1e;
const _: () = assert!(OWN_STACKS == 4);

/// The bytes of one page.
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
    /// With both set, a page gets entry 3 of the page attribute
    /// table: uncacheable, which the boot has looked at
    /// (`features::control::pat_ok`). The processor then reads
    /// exactly what an instruction reads there and nothing around it.
    pub const UNCACHED: u64 = 1 << 3 | 1 << 4;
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
    // A table entry allows everything; the page's own entry decides.
    below_with(p, table, at, virt, bit::WRITE)
}

/// The same, with `rights` on an entry that is made.
fn below_with(
    p: &mut impl Pages,
    table: u64,
    at: u64,
    virt: u64,
    rights: u64,
) -> Result<u64, Error> {
    let place = entry_at(table, at).ok_or(Error::NoMemory)?;
    let entry = p.load(place).ok_or(Error::NoMemory)?;
    if entry & bit::PRESENT != 0 {
        if entry & bit::LARGE != 0 {
            return Err(Error::Taken(virt));
        }
        return Ok(entry & bit::ADDRESS);
    }
    let new = p.page().ok_or(Error::NoMemory)?;
    p.store(place, new | bit::PRESENT | rights)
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

/// Where one core's stacks are: the top of each (a stack grows
/// down), and each page that is mapped. Between any two stacks, below
/// the first and above the last, is a page that is never mapped, so
/// a stack that runs over faults and does not write into the next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stacks {
    /// The top of the stack for calls and traps.
    pub call: u64,
    /// The tops of the stacks of their own, in the order of
    /// [`crate::descriptors::stack`].
    pub own: [u64; OWN_STACKS],
}

impl Stacks {
    /// The stacks of core `core`, or `None` beyond [`MOST_CORES`].
    #[must_use]
    pub fn of(core: u64) -> Option<Stacks> {
        if core >= MOST_CORES {
            return None;
        }
        let base = OWN.checked_add(core.checked_mul(OWN_EACH)?)?;
        // A page left out, then the call stack.
        let call = base.checked_add(PAGE.checked_mul(CALL_PAGES.checked_add(1)?)?)?;
        let mut own = [0u64; OWN_STACKS];
        let mut top = call;
        for slot in &mut own {
            // A page left out, then the stack.
            top = top.checked_add(PAGE.checked_mul(OWN_STACK_PAGES.checked_add(1)?)?)?;
            *slot = top;
        }
        Some(Stacks { call, own })
    }

    /// Where the call stack's first frame ends: what the processor
    /// is told to take at an entry from user mode, and where the
    /// boot core goes on after its boot.
    #[must_use]
    pub const fn enter(&self) -> u64 {
        self.call.saturating_sub(KEPT_ABOVE)
    }

    /// The word above that, which the kernel's image keeps.
    #[must_use]
    pub const fn kept(&self) -> u64 {
        self.call.saturating_sub(8)
    }

    /// Where the words the entry code saves are when the entry came
    /// from a program: the one frame at the top of the call stack.
    #[must_use]
    pub const fn frame(&self) -> u64 {
        self.enter().saturating_sub(crate::descriptors::FRAME_BYTES)
    }

    /// The address of each mapped page, lowest first.
    pub fn pages(&self) -> impl Iterator<Item = u64> + '_ {
        let below = |top: u64, pages: u64| {
            (1..=pages)
                .rev()
                .map(move |n| top.saturating_sub(n.saturating_mul(PAGE)))
        };
        below(self.call, CALL_PAGES).chain(
            self.own
                .iter()
                .flat_map(move |top| below(*top, OWN_STACK_PAGES)),
        )
    }
}

/// Which core's stretch of the kernel's own addresses begins at
/// `own`, of a machine with `cores` cores. The entry code computes
/// `own` from the stack it runs on; a stack pointer that is not on a
/// core's stack gives an address that is no core's, and `None`.
#[must_use]
pub const fn core_at(own: u64, cores: u64) -> Option<u64> {
    if !own.is_multiple_of(OWN_EACH) {
        return None;
    }
    let Some(above) = own.checked_sub(OWN) else {
        return None;
    };
    match above.checked_div(OWN_EACH) {
        Some(core) if core < cores && core < MOST_CORES => Some(core),
        _ => None,
    }
}

/// How far above the start of a core's stretch its call stack ends.
pub const CALL_TOP: u64 = PAGE * (CALL_PAGES + 1);

/// How many pages of tables it takes to map the stacks of `cores`
/// cores and the interrupt table, when nothing of [`OWN`] is mapped
/// yet and the table above it is there (it holds the image): one for
/// the region, one for the interrupt table's 2 MiB, one for each
/// 2 MiB of stacks.
#[must_use]
pub const fn own_tables(cores: u64) -> u64 {
    let each = LARGE / OWN_EACH;
    cores.div_ceil(each).saturating_add(2)
}

/// Map one page of the kernel's own at `virt`, inside [`OWN`]: global,
/// never run, never the user's, written only if `write`.
///
/// # Errors
/// [`Error::BadAddress`] outside the region or off a page;
/// [`Error::Taken`]; [`Error::NoMemory`].
pub fn map_own(
    p: &mut impl Pages,
    root: u64,
    virt: u64,
    phys: u64,
    write: bool,
) -> Result<(), Error> {
    if !virt.is_multiple_of(PAGE) || !(OWN..OWN.saturating_add(HUGE)).contains(&virt) {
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
    let write = if write { bit::WRITE } else { 0 };
    p.store(
        place,
        phys | bit::PRESENT | bit::GLOBAL | bit::NO_EXECUTE | write,
    )
    .ok_or(Error::NoMemory)
}

/// The most pages of tables [`map_devices`] takes for `ranges`
/// ranges when nothing of [`DEVICES`] is mapped yet: for each, one
/// table at each of the two levels below the top, and one for the
/// small pages at each end.
#[must_use]
pub const fn device_tables(ranges: u64) -> u64 {
    ranges.saturating_mul(4)
}

/// What every page of [`DEVICES`] is: written and read, global,
/// never run, never the user's, never cached.
const DEVICE: u64 = bit::PRESENT | bit::WRITE | bit::GLOBAL | bit::NO_EXECUTE | bit::UNCACHED;

/// Map the registers at `base`, `bytes` long, into [`DEVICES`]. A
/// page of 2 MiB is used only where all of it lies in this range,
/// and pages of 4 KiB at the ends (review finding C-H5-3): what lies
/// beside the range, another device's registers perhaps, is not
/// mapped by this.
///
/// The caller decides what may be reached so. How many pages of
/// either size were mapped.
///
/// # Errors
/// [`Error::BadAddress`] for a range that is empty, off a page or
/// beyond [`MOST_DEVICES`]; [`Error::Taken`] where something is
/// mapped already; [`Error::NoMemory`].
pub fn map_devices(p: &mut impl Pages, root: u64, base: u64, bytes: u64) -> Result<u64, Error> {
    let end = base
        .checked_add(bytes)
        .filter(|end| {
            bytes != 0
                && base.is_multiple_of(PAGE)
                && bytes.is_multiple_of(PAGE)
                && *end <= MOST_DEVICES
        })
        .ok_or(Error::BadAddress(base))?;
    let mut at = base;
    let mut pages = 0u64;
    while at < end {
        let virt = DEVICES.checked_add(at).ok_or(Error::BadAddress(at))?;
        let mut table = root;
        for level in [4, 3] {
            table = below(p, table, index(virt, level), virt)?;
        }
        let large = at.is_multiple_of(LARGE) && end.saturating_sub(at) >= LARGE;
        let (place, made, step) = if large {
            (index(virt, 2), at | DEVICE | bit::LARGE, LARGE)
        } else {
            table = below(p, table, index(virt, 2), virt)?;
            (index(virt, 1), at | DEVICE, PAGE)
        };
        let place = entry_at(table, place).ok_or(Error::NoMemory)?;
        if p.load(place).ok_or(Error::NoMemory)? & bit::PRESENT != 0 {
            return Err(Error::Taken(virt));
        }
        p.store(place, made).ok_or(Error::NoMemory)?;
        at = at.saturating_add(step);
        pages = pages.saturating_add(1);
    }
    Ok(pages)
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

/// Whether a page of physical memory may be read through the window:
/// a whole page below [`MOST_DIRECT`], and not in the last 20 MiB
/// below 4 GiB, where the processor's and the board's own registers
/// and the firmware's flash are on every machine of this kind,
/// whatever a memory map calls them.
#[must_use]
pub const fn window_takes(phys: u64) -> bool {
    phys.is_multiple_of(PAGE)
        && phys < MOST_DIRECT
        && !(phys >= WINDOW_NEVER.0 && phys < WINDOW_NEVER.1)
}

/// Map one page of physical memory into the window, to be read and
/// nothing else: never written, never run, never cached, not the
/// user's, and not global, so that loading the top table again after
/// [`drop_window`] leaves no trace of it in the processor. Every
/// table above it allows no more. Mapping the same page again does
/// nothing.
///
/// The caller decides what may be read so: this maps what it is
/// given, if [`window_takes`] it.
///
/// # Errors
/// [`Error::BadAddress`]; [`Error::Taken`] if the place leads
/// elsewhere; [`Error::NoMemory`].
pub fn map_window(p: &mut impl Pages, root: u64, phys: u64) -> Result<(), Error> {
    if !window_takes(phys) {
        return Err(Error::BadAddress(phys));
    }
    let virt = WINDOW.checked_add(phys).ok_or(Error::BadAddress(phys))?;
    let mut table = root;
    for level in [4, 3, 2] {
        table = below_with(p, table, index(virt, level), virt, bit::NO_EXECUTE)?;
    }
    let place = entry_at(table, index(virt, 1)).ok_or(Error::NoMemory)?;
    // Uncached: what the firmware calls reserved may turn out to be
    // a device's registers, and a cached view would let the processor
    // read more of them than the bytes of a table (review of 887d188).
    let made = phys | bit::PRESENT | bit::NO_EXECUTE | bit::UNCACHED;
    let there = p.load(place).ok_or(Error::NoMemory)?;
    if there & bit::PRESENT != 0 {
        return if there == made {
            Ok(())
        } else {
            Err(Error::Taken(virt))
        };
    }
    p.store(place, made).ok_or(Error::NoMemory)
}

/// Take the window out of a top table: every entry of the top table
/// that leads into it. The caller loads the table again afterwards,
/// and from then on nothing is mapped there; the tables that were
/// below stay the caller's pages, reached by nothing.
///
/// # Errors
/// [`Error::NoMemory`] if the table cannot be reached.
pub fn drop_window(p: &mut impl Pages, root: u64) -> Result<(), Error> {
    let first = index(WINDOW, 4);
    for i in first..first.saturating_add(MOST_DIRECT >> 39) {
        let place = entry_at(root, i).ok_or(Error::NoMemory)?;
        if p.load(place).ok_or(Error::NoMemory)? != 0 {
            p.store(place, 0).ok_or(Error::NoMemory)?;
        }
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
    /// Pages the kernel mapped itself.
    pub own: u64,
    /// Pages of either size in the device region.
    pub devices: u64,
}

/// The two marks a processor writes into a page's entry by itself.
const MARKS: u64 = 1 << 5 | 1 << 6;

fn check_table(
    p: &impl Pages,
    table: u64,
    level: u32,
    virt: u64,
    (write, run): (bool, bool),
    (ram, devices): (&impl Fn(u64, u64) -> bool, &impl Fn(u64, u64) -> bool),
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
                (ram, devices),
                seen,
            )?;
            continue;
        }
        // The device region: pages of 4 KiB and 2 MiB with exactly
        // the bits of such a page, each address at its own place,
        // and only what the caller says the kernel drives.
        if (DEVICES..DEVICES.saturating_add(MOST_DEVICES)).contains(&here) {
            let large = if level == 2 { bit::LARGE } else { 0 };
            if level > 2
                || entry & !(bit::ADDRESS | MARKS) != DEVICE | large
                || !write
                || run
                || here.checked_sub(DEVICES) != Some(phys)
                || !devices(phys, span(level))
            {
                return Err(wrong);
            }
            seen.devices = seen.devices.saturating_add(1);
            continue;
        }
        let direct = (DIRECT..DIRECT.saturating_add(MOST_DIRECT)).contains(&here);
        let image = here >= STACK_TOP.saturating_sub(HUGE) && level == 1;
        // The kernel's own pages: small, and never run.
        let own = (OWN..OWN.saturating_add(HUGE)).contains(&here) && level == 1 && !run;
        // Global, never both written and run; the direct map is
        // never run, is memory, and is each address at its own
        // place; nothing is anywhere else.
        if level == 4
            || entry & bit::GLOBAL == 0
            || (write && run)
            || !(direct || image || own)
            || (direct
                && (run || here.checked_sub(DIRECT) != Some(phys) || !ram(phys, span(level))))
        {
            return Err(wrong);
        }
        if direct {
            seen.direct = seen.direct.saturating_add(1);
        } else if own {
            seen.own = seen.own.saturating_add(1);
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
/// the image and the stack are in pages of 4 KiB. Nothing is in the
/// device region: the loader maps nothing there.
///
/// # Errors
/// [`Error::Wrong`] with the first address that is not so, or that
/// cannot be looked at.
pub fn check_half(
    p: &impl Pages,
    root: u64,
    ram: impl Fn(u64, u64) -> bool,
) -> Result<Half, Error> {
    check_half_with(p, root, ram, |_, _| false)
}

/// [`check_half`] of a top table the kernel has mapped its device
/// region into ([`map_devices`]): the same of everything else, and
/// in that region every page is one of 4 KiB or 2 MiB with exactly
/// the bits such a page has, maps each address at its own place and
/// lies wholly in what `devices` says the kernel drives. The whole
/// half is looked at again, not the region alone: a builder that
/// wrote outside its own entries is found too.
///
/// # Errors
/// As [`check_half`].
pub fn check_half_with(
    p: &impl Pages,
    root: u64,
    ram: impl Fn(u64, u64) -> bool,
    devices: impl Fn(u64, u64) -> bool,
) -> Result<Half, Error> {
    let half = root
        .checked_add(256 * 8)
        .ok_or(Error::Wrong(0xffff_8000_0000_0000))?;
    check_copied_half(p, half, ram, devices)
}

/// [`check_half_with`] of the kernel's half alone: the 256 words at
/// `half`, which are the upper half of a top table or a copy of one
/// that is kept by itself, as the page is that every later top table
/// is made from. Nothing but those words and what they lead to is
/// read (review finding C-H5-4).
///
/// # Errors
/// As [`check_half`].
pub fn check_copied_half(
    p: &impl Pages,
    half: u64,
    ram: impl Fn(u64, u64) -> bool,
    devices: impl Fn(u64, u64) -> bool,
) -> Result<Half, Error> {
    let mut seen = Half::default();
    for i in 256..512u64 {
        let virt = 0xffff_0000_0000_0000 | i.checked_shl(39).unwrap_or(0);
        let wrong = Error::Wrong(virt);
        let entry = entry_at(half, i.saturating_sub(256))
            .and_then(|at| p.load(at))
            .ok_or(wrong)?;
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
            (&ram, &devices),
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

/// How many pages the table a starting processor loads takes: one
/// of each level.
pub const START_TABLES: u64 = 4;

/// Make the table a processor loads while it starts (hardware layer
/// design §5c, H4-4): the kernel's half as `kernel_root` has it, and
/// below it one page and nothing else, the start page at its own
/// address, to read and run and not to write. The four pages at
/// `tables` become the table; all of them are written whole. Returns
/// the top table, which is the first.
///
/// # Errors
/// [`Error::BadAddress`] unless `page` is a page's address below
/// 1 MiB and not 0, and the tables lie below 4 GiB, where a processor
/// that has not yet 64 bits can name them; [`Error::NoMemory`] where a
/// word cannot be reached.
pub fn start_table(
    p: &mut impl Pages,
    kernel_root: u64,
    tables: u64,
    page: u64,
) -> Result<u64, Error> {
    const LOW: u64 = 1 << 20;
    const NAMED_IN_32_BITS: u64 = 1 << 32;
    if page == 0 || !page.is_multiple_of(PAGE) || page >= LOW {
        return Err(Error::BadAddress(page));
    }
    let end = START_TABLES
        .checked_mul(PAGE)
        .and_then(|bytes| tables.checked_add(bytes));
    if !tables.is_multiple_of(PAGE) || tables == 0 || end.is_none_or(|end| end > NAMED_IN_32_BITS) {
        return Err(Error::BadAddress(tables));
    }
    let level = |n: u64| n.checked_mul(PAGE).and_then(|at| tables.checked_add(at));
    let (Some(top), Some(third), Some(second), Some(first)) =
        (level(0), level(1), level(2), level(3))
    else {
        return Err(Error::BadAddress(tables));
    };
    for table in [top, third, second, first] {
        for i in 0..512 {
            let at = entry_at(table, i).ok_or(Error::NoMemory)?;
            p.store(at, 0).ok_or(Error::NoMemory)?;
        }
    }
    for i in 256..512 {
        let from = entry_at(kernel_root, i).ok_or(Error::NoMemory)?;
        let to = entry_at(top, i).ok_or(Error::NoMemory)?;
        let word = p.load(from).ok_or(Error::NoMemory)?;
        p.store(to, word).ok_or(Error::NoMemory)?;
    }
    for (table, next) in [(top, third), (third, second), (second, first)] {
        p.store(table, next | bit::PRESENT | bit::WRITE)
            .ok_or(Error::NoMemory)?;
    }
    let leaf = entry_at(first, index(page, 1)).ok_or(Error::NoMemory)?;
    p.store(leaf, page | bit::PRESENT).ok_or(Error::NoMemory)?;
    Ok(top)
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

    /// The table a starting processor loads has the kernel's half
    /// and, below it, the start page at its own address to run and
    /// read, and not one other page.
    #[test]
    fn a_starting_processors_table_maps_its_page_and_the_kernel_and_nothing_else() {
        let mut a = Arena::new(16);
        let root = new_root(&mut a).unwrap();
        map_direct(&mut a, root, 0, HUGE).unwrap();
        let tables = a.page().unwrap();
        for _ in 1..START_TABLES {
            a.page().unwrap();
        }
        // The pages hold what was there before.
        for i in 0..START_TABLES * 512 {
            a.store(tables + i * 8, 0xdead_beef_dead_beef).unwrap();
        }
        let page = 0x9_f000;
        let top = start_table(&mut a, root, tables, page).unwrap();
        assert_eq!(top, tables);
        let found = walk(&a, top, page).unwrap();
        assert_eq!(
            (found.phys, found.write, found.run, found.user, found.bytes),
            (page, false, true, false, PAGE)
        );
        // The kernel's half is the kernel's, word for word.
        for i in 256..512 {
            assert_eq!(a.load(top + i * 8), a.load(root + i * 8));
        }
        assert_eq!(
            walk(&a, top, DIRECT + 0x1234_5000).map(|f| f.phys),
            Some(0x1234_5000)
        );
        // Below it: one entry in each table, and that is all.
        for (n, at) in [(0u64, 0u64), (1, 0), (2, 0), (3, page >> 12)] {
            let table = tables + n * PAGE;
            let half = if n == 0 { 256 } else { 512 };
            let present: std::vec::Vec<u64> = (0..half)
                .filter(|i| a.load(table + i * 8).unwrap() & bit::PRESENT != 0)
                .collect();
            assert_eq!(present, [at], "table {n}");
        }
        for near in [page - PAGE, page + PAGE, 0, 0x10_0000] {
            assert!(walk(&a, top, near).is_none());
        }
        // A page that cannot be started on, or tables a processor
        // cannot name yet: nothing is written.
        let before = a.words.clone();
        for bad in [0u64, 0x10_0000, 0x9_f800] {
            assert_eq!(
                start_table(&mut a, root, tables, bad),
                Err(Error::BadAddress(bad))
            );
        }
        let high = (1u64 << 32) - 3 * PAGE;
        assert_eq!(
            start_table(&mut a, root, high, page),
            Err(Error::BadAddress(high))
        );
        assert_eq!(a.words, before);
    }

    /// A page in the window can be read and nothing else, the look at
    /// the kernel's half refuses a table that still has one, and
    /// after the window is dropped nothing leads there.
    #[test]
    fn a_page_in_the_window_is_read_only_and_gone_when_the_window_is_dropped() {
        let mut a = Arena::new(16);
        let root = new_root(&mut a).unwrap();
        map_direct(&mut a, root, 0, HUGE).unwrap();
        let ram = |base: u64, bytes: u64| base + bytes <= HUGE;
        let before = check_half(&a, root, ram).unwrap();
        // Two that touch, one far off, and one under another entry of
        // the top table.
        let pages = [0x8000_0000u64, 0x8000_1000, 0x7_4000_0000, 0x90_0000_0000];
        let was = a.words.clone();
        for page in pages {
            map_window(&mut a, root, page).unwrap();
            // Again does nothing, and takes no page.
            let left = a.left;
            map_window(&mut a, root, page).unwrap();
            assert_eq!(a.left, left);
            let found = walk(&a, root, WINDOW + page + 0x123).unwrap();
            assert_eq!(found.phys, page + 0x123);
            assert_eq!(
                (
                    found.write,
                    found.run,
                    found.user,
                    found.global,
                    found.bytes
                ),
                (false, false, false, false, PAGE)
            );
        }
        // Every entry made for it, at every level, says so itself:
        // none leans on the entry above it.
        let made: std::vec::Vec<u64> = a
            .words
            .iter()
            .filter(|(at, word)| was.get(at).copied().unwrap_or(0) != **word)
            .map(|(_, word)| *word)
            .collect();
        assert_eq!(made.len(), 4 + 1 + 3 + 4);
        // The four pages are uncached; a table above them is memory
        // like any other.
        let uncached = made.iter().filter(|e| **e & bit::UNCACHED != 0);
        assert!(uncached
            .clone()
            .all(|e| pages.contains(&(*e & bit::ADDRESS))));
        assert!(uncached
            .clone()
            .all(|e| *e & bit::UNCACHED == bit::UNCACHED));
        assert_eq!(uncached.count(), pages.len());
        for entry in made {
            assert_eq!(
                entry & (bit::PRESENT | bit::WRITE | bit::USER | bit::GLOBAL | bit::LARGE),
                bit::PRESENT,
                "{entry:x}"
            );
            assert_ne!(entry & bit::NO_EXECUTE, 0, "{entry:x}");
        }
        // The pages beside them are not there.
        assert!(walk(&a, root, WINDOW + 0x8000_2000).is_none());
        assert!(walk(&a, root, WINDOW + 0x7fff_f000).is_none());
        // A table with a window in it is not the kernel's half as it
        // must be: the boot cannot go on with one open.
        assert_eq!(
            check_half(&a, root, ram),
            Err(Error::Wrong(WINDOW + pages[0]))
        );
        drop_window(&mut a, root).unwrap();
        for page in pages {
            assert!(walk(&a, root, WINDOW + page).is_none());
        }
        assert_eq!(check_half(&a, root, ram), Ok(before));
    }

    /// What is never read through the window, whatever a map says.
    #[test]
    fn the_window_takes_no_fixed_registers_and_nothing_beyond_it() {
        let mut a = Arena::new(8);
        let root = new_root(&mut a).unwrap();
        for bad in [
            0xfec0_0000u64,
            0xfee0_0000,
            0xfed9_0000,
            0xffff_f000,
            0x8000_0800,
            MOST_DIRECT,
            !0xfff,
        ] {
            assert!(!window_takes(bad), "{bad:x}");
            let left = a.left;
            assert_eq!(map_window(&mut a, root, bad), Err(Error::BadAddress(bad)));
            assert_eq!(a.left, left, "a refused page took a table");
        }
        for good in [0u64, 0xfebf_f000, 0x1_0000_0000, MOST_DIRECT - PAGE] {
            assert!(window_takes(good), "{good:x}");
        }
        assert!((256..512).all(|i| a.load(root + i * 8) == Some(0)));
        // Without a page for a table, nothing is left half made that
        // a later walk would follow.
        let mut none = Arena::new(2);
        let root = new_root(&mut none).unwrap();
        assert_eq!(
            map_window(&mut none, root, 0x8000_0000),
            Err(Error::NoMemory)
        );
        assert!(walk(&none, root, WINDOW + 0x8000_0000).is_none());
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

    /// A core's stacks: each with an unmapped page on both sides,
    /// none over another core's, all inside the kernel's own region.
    #[test]
    fn stacks_have_a_page_that_is_not_mapped_on_each_side() {
        // The first frame of a call stack ends two words below its
        // top; the upper of the two is kept for the image.
        let first = Stacks::of(0).unwrap();
        assert_eq!(first.call, OWN + 0x5000);
        assert_eq!((first.enter(), first.kept()), (OWN + 0x4ff0, OWN + 0x4ff8));
        assert_eq!(KEPT_ABOVE, 16);
        assert_eq!(first.frame(), OWN + 0x4ff0 - 176);
        assert_eq!(CALL_TOP, 0x5000);
        // Which core a stretch is: only its exact start, only below
        // the number of cores there are.
        assert_eq!(core_at(OWN, 1), Some(0));
        assert_eq!(core_at(OWN + 3 * OWN_EACH, 4), Some(3));
        assert_eq!(core_at(OWN + 255 * OWN_EACH, 256), Some(255));
        for (own, cores) in [
            (OWN, 0),
            (OWN + OWN_EACH, 1),
            (OWN + 4 * OWN_EACH, 4),
            (OWN + 256 * OWN_EACH, 1000),
            (OWN + 0x1000, 4),
            (OWN - OWN_EACH, 4),
            (0, 4),
            (0x7fff_fffe_0000, 4),
            (INTERRUPT_TABLE, 4),
            (!(OWN_EACH - 1), 4),
        ] {
            assert_eq!(core_at(own, cores), None, "{own:x} of {cores}");
        }
        for core in 0..MOST_CORES {
            let s = Stacks::of(core).unwrap();
            // Every stack of a core, at any depth, masks to the
            // core's own start.
            let start = OWN + core * OWN_EACH;
            for top in [s.call].into_iter().chain(s.own) {
                assert_eq!((top - 8) & !(OWN_EACH - 1), start);
            }
            for page in s.pages() {
                assert_eq!(page & !(OWN_EACH - 1), start);
            }
            assert_eq!(core_at(start, MOST_CORES), Some(core));
            assert_eq!(s.call, start + CALL_TOP);
        }
        let mut a = Arena::new(64);
        let root = new_root(&mut a).unwrap();
        map_page(&mut a, root, IMAGE, 0x20_0000, Use::Run).unwrap();
        let mut mapped = std::collections::BTreeSet::new();
        for core in [0, 1, 2, MOST_CORES - 1] {
            let s = Stacks::of(core).unwrap();
            let pages: std::vec::Vec<u64> = s.pages().collect();
            assert_eq!(pages.len() as u64, STACK_PAGES);
            for (n, virt) in pages.iter().enumerate() {
                assert!(mapped.insert(*virt), "page {virt:x} twice");
                assert!((OWN..INTERRUPT_TABLE).contains(virt));
                map_own(&mut a, root, *virt, 0x40_0000 + (n as u64) * PAGE, true).unwrap();
            }
            // Each top is the end of a mapped page and the start of one
            // that is not; the byte below each stack's lowest page is
            // not mapped either.
            let sizes = [(s.call, CALL_PAGES)]
                .into_iter()
                .chain(s.own.iter().map(|t| (*t, OWN_STACK_PAGES)));
            for (top, size) in sizes {
                assert_eq!(top % 16, 0);
                let f = walk(&a, root, top - 8).unwrap();
                assert!(f.write && !f.run && !f.user && f.global && f.bytes == PAGE);
                assert_eq!(walk(&a, root, top), None, "above {top:x}");
                assert!(walk(&a, root, top - size * PAGE).is_some());
                assert_eq!(walk(&a, root, top - size * PAGE - 8), None, "below {top:x}");
            }
        }
        assert_eq!(Stacks::of(MOST_CORES), None);
        // Where they are, written out: a page left out at the start
        // of each core's part, 16 KiB, and four times a page left
        // out and 8 KiB.
        assert_eq!(
            Stacks::of(0).unwrap(),
            Stacks {
                call: OWN + 0x5000,
                own: [OWN + 0x8000, OWN + 0xb000, OWN + 0xe000, OWN + 0x1_1000],
            }
        );
        assert_eq!(Stacks::of(3).unwrap().call, OWN + 3 * 0x2_0000 + 0x5000);
        // The tables are still as the kernel accepts them, and the
        // pages are counted as its own.
        let half = check_half(&a, root, |_, _| true).unwrap();
        assert_eq!((half.own, half.image), (4 * STACK_PAGES, 1));
        // Read-only, as the interrupt table is mapped.
        map_own(&mut a, root, INTERRUPT_TABLE, 0x50_0000, false).unwrap();
        let f = walk(&a, root, INTERRUPT_TABLE).unwrap();
        assert!(!f.write && !f.run && !f.user && f.global);
        // Outside the region, off a page, or there already.
        for (virt, phys) in [
            (OWN - PAGE, 0x1000),
            (OWN + HUGE, 0x1000),
            (OWN + 8, 0x1000),
            (IMAGE, 0x1000),
        ] {
            assert_eq!(
                map_own(&mut a, root, virt, phys, true),
                Err(Error::BadAddress(virt))
            );
        }
        assert_eq!(
            map_own(&mut a, root, INTERRUPT_TABLE + PAGE, 0x1008, true),
            Err(Error::BadAddress(0x1008))
        );
        assert_eq!(
            map_own(&mut a, root, INTERRUPT_TABLE, 0x1000, true),
            Err(Error::Taken(INTERRUPT_TABLE))
        );
        // A page of the kernel's own that could be run is refused.
        let s = Stacks::of(0).unwrap();
        let mut table = root;
        for l in [4, 3, 2] {
            table = a.load(table + index(s.call - PAGE, l) * 8).unwrap() & bit::ADDRESS;
        }
        let at = table + index(s.call - PAGE, 1) * 8;
        let entry = a.load(at).unwrap();
        a.store(at, entry & !bit::NO_EXECUTE).unwrap();
        assert!(matches!(
            check_half(&a, root, |_, _| true),
            Err(Error::Wrong(_))
        ));
    }

    /// In the kernel's own region a page that is only read may not
    /// be run either, and nothing there is a large page.
    #[test]
    fn nothing_of_the_kernels_own_is_run_or_large() {
        let build = || {
            let mut a = Arena::new(64);
            let root = new_root(&mut a).unwrap();
            map_page(&mut a, root, IMAGE, 0x20_0000, Use::Run).unwrap();
            map_own(&mut a, root, INTERRUPT_TABLE, 0x50_0000, false).unwrap();
            (a, root)
        };
        let table_at = |a: &Arena, root: u64, level: u32| {
            let mut table = root;
            for l in (level + 1..=4).rev() {
                table = a.load(table + index(INTERRUPT_TABLE, l) * 8).unwrap() & bit::ADDRESS;
            }
            table + index(INTERRUPT_TABLE, level) * 8
        };
        let (mut a, root) = build();
        assert_eq!(check_half(&a, root, |_, _| true).unwrap().own, 1);
        let at = table_at(&a, root, 1);
        let entry = a.load(at).unwrap();
        assert_eq!(entry & bit::WRITE, 0);
        a.store(at, entry & !bit::NO_EXECUTE).unwrap();
        assert_eq!(
            check_half(&a, root, |_, _| true),
            Err(Error::Wrong(INTERRUPT_TABLE))
        );
        // The same 2 MiB as one page, read-only and never run.
        let (mut a, root) = build();
        let at = table_at(&a, root, 2);
        a.store(
            at,
            0x60_0000 | bit::PRESENT | bit::GLOBAL | bit::NO_EXECUTE | bit::LARGE,
        )
        .unwrap();
        assert_eq!(
            check_half(&a, root, |_, _| true),
            Err(Error::Wrong(INTERRUPT_TABLE))
        );
    }

    /// Every entry below `table`, with its level (4 for the top).
    fn entries(a: &Arena, table: u64, level: u32, into: &mut std::vec::Vec<(u64, u32, u64)>) {
        for i in 0..512 {
            let at = table + i * 8;
            let entry = a.load(at).unwrap();
            if entry & bit::PRESENT == 0 {
                continue;
            }
            into.push((at, level, entry));
            if level > 1 && entry & bit::LARGE == 0 {
                entries(a, entry & bit::ADDRESS, level - 1, into);
            }
        }
    }

    /// What a processor refuses with a fault at the first use of an
    /// entry, and the translator in the cloud does not look at: a bit
    /// where the level has none (quirks register, Q-31c). Checked on
    /// every word every builder here makes. Then the two marks a
    /// processor writes into entries by itself, set everywhere: the
    /// look at the kernel's half and every walk answer as before, and
    /// what is dropped is dropped.
    #[test]
    fn no_entry_has_a_bit_its_level_has_not_and_the_processors_marks_change_nothing() {
        let mut a = Arena::new(128);
        let root = new_root(&mut a).unwrap();
        map_direct(&mut a, root, 0, 3 * HUGE).unwrap();
        map_low(&mut a, root, 0, HUGE).unwrap();
        for (n, to) in [Use::Read, Use::Write, Use::Run].into_iter().enumerate() {
            let n = n as u64;
            map_page(&mut a, root, IMAGE + n * PAGE, 0x20_0000 + n * PAGE, to).unwrap();
        }
        map_own(&mut a, root, INTERRUPT_TABLE, 0x50_0000, false).unwrap();
        map_own(&mut a, root, STOPPING, 0x50_1000, true).unwrap();
        let s = Stacks::of(1).unwrap();
        for (n, page) in s.pages().enumerate() {
            map_own(&mut a, root, page, 0x60_0000 + n as u64 * PAGE, true).unwrap();
        }
        map_window(&mut a, root, 0x7_0000_0000).unwrap();
        let tables = a.page().unwrap();
        for _ in 1..START_TABLES {
            a.page().unwrap();
        }
        let start = start_table(&mut a, root, tables, 0x9_f000).unwrap();

        let mut all = std::vec::Vec::new();
        entries(&a, root, 4, &mut all);
        entries(&a, start, 4, &mut all);
        assert!(all.len() > 40);
        let mut large = [0u32; 5];
        for (at, level, entry) in &all {
            let said = std::format!("{entry:#x} at {at:#x}, level {level}");
            // Nothing between the address and the no-execute bit, and
            // no address beyond what the narrowest processor this
            // kernel boots on has (the boot refuses memory above its
            // processor's own width).
            assert_eq!(entry & 0x7ff0_0000_0000_0000, 0, "{said}");
            let is_large = entry & bit::LARGE != 0;
            match level {
                // The top table has no pages, and its entries are
                // never global.
                4 => assert_eq!(entry & (bit::LARGE | bit::GLOBAL), 0, "{said}"),
                // In a page of 1 GiB or 2 MiB the bits below its size
                // are no address: bit 12 is a memory type and the
                // rest must be nought.
                3 | 2 if is_large => {
                    let size = if *level == 3 { HUGE } else { LARGE };
                    assert_eq!(entry & bit::ADDRESS & (size - 1), 0, "{said}");
                    large[*level as usize] += 1;
                }
                // In a page of 4 KiB that bit is a memory type too:
                // never set.
                1 => assert!(!is_large, "{said}"),
                _ => {}
            }
        }
        // The direct map is in pages of 1 GiB (three, met again
        // through the starting processor's table, and one of the low
        // half); nothing here makes a page of 2 MiB.
        assert_eq!(large, [0, 0, 0, 7, 0]);

        let probes: std::vec::Vec<u64> = [
            DIRECT + 0x1234_5000,
            0x1234_5000,
            IMAGE,
            IMAGE + PAGE,
            IMAGE + 2 * PAGE,
            INTERRUPT_TABLE,
            STOPPING,
            WINDOW + 0x7_0000_0000,
            s.call - PAGE,
        ]
        .into();
        let answers = |a: &Arena| {
            let walks: std::vec::Vec<_> = probes
                .iter()
                .map(|v| {
                    let f = walk(a, root, *v).unwrap();
                    (f.phys, f.write, f.run, f.user, f.global, f.bytes)
                })
                .collect();
            (walks, walk(a, start, 0x9_f000).map(|f| (f.phys, f.run)))
        };
        let before = answers(&a);
        // With the window and the low half the look refuses; without
        // them it counts.
        const ACCESSED: u64 = 1 << 5;
        const DIRTY: u64 = 1 << 6;
        for (at, level, entry) in &all {
            let leaf = *level == 1 || entry & bit::LARGE != 0;
            let marks = if leaf { ACCESSED | DIRTY } else { ACCESSED };
            a.store(*at, entry | marks).unwrap();
        }
        assert_eq!(answers(&a), before);
        drop_window(&mut a, root).unwrap();
        drop_low(&mut a, root).unwrap();
        assert!(walk(&a, root, WINDOW + 0x7_0000_0000).is_none());
        assert!(walk(&a, root, 0x1234_5000).is_none());
        let half = check_half(&a, root, |_, _| true).unwrap();
        assert_eq!((half.direct, half.image), (3, 3));
        // Mapping beside what is marked finds the tables that are
        // there and takes no new one.
        let pages = a.left;
        map_page(&mut a, root, IMAGE + 3 * PAGE, 0x20_3000, Use::Read).unwrap();
        map_own(&mut a, root, STOPPING + PAGE, 0x50_2000, true).unwrap();
        assert_eq!(a.left, pages);
    }

    /// The device region (design point H5-15). Configuration space
    /// is 1 MiB a bus, so a range of it may begin or end inside a
    /// page of 2 MiB whose other half is another device's: such a
    /// page is never made (review finding C-H5-3). The look counts
    /// the region's pages, and refuses each way one of them could be
    /// other than it must be.
    #[test]
    fn the_device_region_maps_what_it_is_given_and_nothing_beside_it() {
        let mut a = Arena::new(64);
        let root = new_root(&mut a).unwrap();
        map_direct(&mut a, root, 0, HUGE).unwrap();
        map_page(&mut a, root, IMAGE, 0x20_0000, Use::Run).unwrap();
        let before = a.left;
        // Configuration space from bus 1 to bus 5 where bus 0 would
        // be at 0xe000_0000, and a unit's registers.
        let (config, unit) = ((0xe010_0000u64, 5u64 << 20), (0xfeb8_0000u64, 1u64 << 19));
        // One mebibyte of small pages, two large pages, and none at
        // the end, which is on a boundary.
        assert_eq!(map_devices(&mut a, root, config.0, config.1), Ok(256 + 2));
        assert_eq!(map_devices(&mut a, root, unit.0, unit.1), Ok(128));
        assert!(u64::from(before - a.left) <= device_tables(2));
        let within =
            |(base, bytes): (u64, u64), at: u64, size: u64| at >= base && at + size <= base + bytes;
        let devices = |at: u64, size: u64| within(config, at, size) || within(unit, at, size);
        let ram = |base: u64, bytes: u64| base + bytes <= HUGE;
        let half = check_half_with(&a, root, ram, devices).unwrap();
        assert_eq!((half.devices, half.direct, half.image), (386, 1, 1));
        // Bus 0 and what follows the range are not reached.
        for (at, there) in [
            (0xe000_0000, false),
            (0xe00f_f000, false),
            (0xe010_0000, true),
            (0xe05f_f000, true),
            (0xe060_0000, false),
            (0xfeb7_f000, false),
            (0xfebf_f000, true),
            (0xfec0_0000, false),
        ] {
            let found = walk(&a, root, DEVICES + at);
            assert_eq!(found.is_some(), there, "{at:#x}");
            if let Some(f) = found {
                assert_eq!(
                    (f.phys, f.write, f.run, f.user, f.global),
                    (at, true, false, false, true)
                );
            }
        }
        // Every entry has the bits of its level and no other.
        let mut all = std::vec::Vec::new();
        entries(&a, root, 4, &mut all);
        let leaves: std::vec::Vec<_> = all
            .iter()
            .filter(|(_, level, entry)| {
                (*level == 1 || entry & bit::LARGE != 0) && entry & bit::UNCACHED != 0
            })
            .copied()
            .collect();
        assert_eq!(leaves.len(), 386);
        for (_, level, entry) in &leaves {
            let size = if *level == 2 { LARGE } else { PAGE };
            assert_eq!(entry & bit::ADDRESS & (size - 1), 0);
            assert_eq!(entry & 0x7ff0_0000_0000_0000, 0);
        }

        // A look that is told of no device region refuses it, and so
        // does one that is told of less.
        assert!(matches!(check_half(&a, root, ram), Err(Error::Wrong(_))));
        let less = |at: u64, size: u64| within(config, at, size);
        assert_eq!(
            check_half_with(&a, root, ram, less),
            Err(Error::Wrong(DEVICES + unit.0))
        );
        // The marks a processor leaves change nothing; any other bit
        // does, and so does another address.
        let (small, large) = (
            leaves.iter().find(|l| l.1 == 1).unwrap(),
            leaves.iter().find(|l| l.1 == 2).unwrap(),
        );
        for (at, _, entry) in [small, large] {
            a.store(*at, entry | MARKS).unwrap();
            assert_eq!(check_half_with(&a, root, ram, devices), Ok(half));
            for other in [
                entry & !bit::WRITE,
                entry & !bit::GLOBAL,
                entry & !bit::NO_EXECUTE,
                entry & !bit::UNCACHED,
                entry & !(1 << 3),
                entry | bit::USER,
                entry | 1 << 9,
                entry ^ LARGE,
            ] {
                a.store(*at, other).unwrap();
                assert!(
                    matches!(
                        check_half_with(&a, root, ram, devices),
                        Err(Error::Wrong(_))
                    ),
                    "{other:#x}"
                );
            }
            a.store(*at, *entry).unwrap();
        }

        // What is mapped is not mapped again, in either size.
        assert!(matches!(
            map_devices(&mut a, root, 0xe000_0000, 2 << 20),
            Err(Error::Taken(_))
        ));
        assert!(matches!(
            map_devices(&mut a, root, 0xe040_0000, PAGE),
            Err(Error::Taken(_))
        ));
        // Nothing empty, off a page or beyond the region.
        for (base, bytes) in [
            (0xd000_0000, 0),
            (0xd000_0800, PAGE),
            (0xd000_0000, PAGE + 1),
            (MOST_DEVICES, PAGE),
            (MOST_DEVICES - PAGE, 2 * PAGE),
            (u64::MAX - PAGE + 1, PAGE),
        ] {
            assert_eq!(
                map_devices(&mut a, root, base, bytes),
                Err(Error::BadAddress(base)),
                "{base:#x} {bytes:#x}"
            );
        }
        assert_eq!(map_devices(&mut a, root, MOST_DEVICES - PAGE, PAGE), Ok(1));
        // The half by itself reads as the table does, from a copy
        // that has nothing of a table before it.
        let mut copy = Arena::new(1);
        let page = copy.page().unwrap();
        for i in 0..256 {
            copy.store(page + i * 8, a.load(root + (256 + i) * 8).unwrap())
                .unwrap();
        }
        let both = |at: u64| copy.load(at).filter(|_| at >= page).or_else(|| a.load(at));
        struct Both<F>(F);
        impl<F: Fn(u64) -> Option<u64>> Pages for Both<F> {
            fn page(&mut self) -> Option<u64> {
                None
            }
            fn load(&self, at: u64) -> Option<u64> {
                (self.0)(at)
            }
            fn store(&mut self, _: u64, _: u64) -> Option<()> {
                None
            }
        }
        let whole = check_half_with(&a, root, ram, |_, _| true).unwrap();
        assert_eq!(
            check_copied_half(&Both(both), page, ram, |_, _| true),
            Ok(whole)
        );
        // A page of 1 GiB there is refused whatever lies in it.
        let top = entry_at(root, index(DEVICES, 4)).unwrap();
        let third = entry_at(a.load(top).unwrap() & bit::ADDRESS, 8).unwrap();
        a.store(third, (8 * HUGE) | DEVICE | bit::LARGE).unwrap();
        assert!(matches!(
            check_half_with(&a, root, ram, |_, _| true),
            Err(Error::Wrong(_))
        ));
    }

    /// The pages of tables the kernel sets aside for its own region
    /// are the pages the mapping takes: not one more, not one less.
    #[test]
    fn the_stacks_of_any_number_of_cores_take_the_tables_counted_for_them() {
        for cores in [1, 15, 16, 17, 32, 33, MOST_CORES] {
            let mut a = Arena::new(64);
            let root = new_root(&mut a).unwrap();
            map_page(&mut a, root, IMAGE, 0x20_0000, Use::Run).unwrap();
            let before = a.left;
            for core in 0..cores {
                for virt in Stacks::of(core).unwrap().pages() {
                    map_own(&mut a, root, virt, 0x40_0000, true).unwrap();
                }
            }
            map_own(&mut a, root, INTERRUPT_TABLE, 0x50_0000, false).unwrap();
            assert_eq!(
                u64::from(before - a.left),
                own_tables(cores),
                "{cores} cores"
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
