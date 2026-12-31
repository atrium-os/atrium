//! The first image's translation tables (the note on arm64 §7, step 4),
//! decided here and written by the image: 4 KiB granule, a 48-bit space
//! for each half (`T0SZ = T1SZ = 16`), four levels as Columen's own
//! tables have them (and as `registers::USER_END` takes them), and the
//! bits of every entry. Columen's own tables come with `Mem`'s architecture
//! (`columen_core::Aarch64`); these are what the boot core runs on to
//! begin with.
//!
//! No hardware access or dirty flags (Vaahana's HVF guest has none, and
//! the kernel does not rely on them): every entry is made with `AF = 1`,
//! and a page EL0 may write is made writable from the start.

/// The granule.
pub const PAGE: u64 = 4096;
/// Bits of a virtual address each half of the space has.
pub const VA_BITS: u32 = 48;
/// `T0SZ` and `T1SZ`.
pub const TSZ: u64 = 64 - 48;

/// `MAIR_EL1`: attribute 0 normal memory, write-back, read and write
/// allocate, inner and outer; attribute 1 device-nGnRE. The order of
/// `columen_core::Aarch64`'s entries (the kernel's thread, 2026-12-31):
/// the other way round, the core's entries would make RAM device memory
/// and give a cell's device registers a cached mapping.
pub const MAIR: u64 = 0xff | 0x04 << 8;

/// `MAIR_EL1` as [`MAIR`], the only value the architecture crate writes
/// there.
#[must_use]
pub const fn mair() -> Mair {
    Mair(MAIR)
}

/// A value of `MAIR_EL1` made here ([`mair`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mair(u64);

impl Mair {
    /// The register's value.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }
}

/// A value of `TCR_EL1` made by [`tcr`], the only one the architecture
/// crate writes there: the table format the kernel's tables are made
/// in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tcr(u64);

impl Tcr {
    /// The register's value.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }
}
/// Attribute index of normal memory.
pub const NORMAL: u64 = 0;
/// Attribute index of device memory.
pub const DEVICE: u64 = 1;
// The entries the core writes name the same two.
const _: () = assert!(
    NORMAL == columen_core::Aarch64::ORDINARY_MEMORY
        && DEVICE == columen_core::Aarch64::DEVICE_MEMORY
);

/// `TCR_EL1`: `T0SZ`, `T1SZ`, 4 KiB granules in both halves, inner
/// shareable write-back walks in both, `EPD1 = 0` (the kernel is in the
/// upper half), `IPS` from `ID_AA64MMFR0_EL1.PARange`,
/// `TBI0 = 0` (review rule A64-4), `AS = 0` (8-bit ASIDs, which every
/// processor has).
#[must_use]
pub const fn tcr(pa_range: u64) -> Tcr {
    Tcr(TCR | ips(pa_range) << 32)
}

/// [`tcr`] but its `IPS`, for the entry, which adds it.
pub const TCR: u64 = {
    let walks = 0b11 << 12 | 0b01 << 10 | 0b01 << 8; // SH0, ORGN0, IRGN0
    let upper = 0b10 << 30 | 0b11 << 28 | 0b01 << 26 | 0b01 << 24 | TSZ << 16; // TG1, SH1, ORGN1, IRGN1, T1SZ
    TSZ | walks | upper
};

/// `IPS` for `PARange`: the same, up to 52 bits.
#[must_use]
pub const fn ips(pa_range: u64) -> u64 {
    if pa_range > 0b110 {
        0b110
    } else {
        pa_range
    }
}

/// An entry that points to the next table.
const TABLE: u64 = 0b11;
/// A block at level 1 or 2.
const BLOCK: u64 = 0b01;
/// A page at level 3.
const PAGE_ENTRY: u64 = 0b11;
/// Access flag.
const AF: u64 = 1 << 10;
/// Inner shareable.
const ISH: u64 = 0b11 << 8;
/// `AP[1]`: EL0 may reach it.
const AP_EL0: u64 = 1 << 6;
/// `AP[2]`: read-only.
const AP_RO: u64 = 1 << 7;
/// Not global: belongs to one ASID.
const NG: u64 = 1 << 11;
/// The kernel may not run it.
const PXN: u64 = 1 << 53;
/// EL0 may not run it.
const UXN: u64 = 1 << 54;

/// What a mapping is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The kernel's code: read-only, run by the kernel, never by EL0.
    KernelCode,
    /// The kernel's data: read and write, run by nobody.
    KernelData,
    /// The kernel's constants: read-only, run by nobody.
    KernelConstant,
    /// Device registers: the kernel's, run by nobody.
    Device,
    /// A program's code: read-only for EL0, run by EL0 only.
    UserCode,
    /// A program's data: read and write for EL0, run by nobody.
    UserData,
    /// The same, made without `AF`: the kernel never makes one. For a
    /// test image's plant alone (C-SF-1): the tables let the program in
    /// and the processor does not, for ever.
    UserDataUnaccessed,
}

/// The bits of a leaf entry of `kind`, without its address or type.
/// No entry is both writable and executable at any level, and EL0's
/// pages are never the kernel's to run (`PXN` on every EL0 page:
/// `SCTLR_EL1.WXN` and PAN keep the rest).
#[must_use]
pub const fn leaf(kind: Kind) -> u64 {
    match kind {
        Kind::KernelCode => AF | ISH | NORMAL << 2 | AP_RO | UXN,
        Kind::KernelData => AF | ISH | NORMAL << 2 | UXN | PXN,
        Kind::KernelConstant => AF | ISH | NORMAL << 2 | AP_RO | UXN | PXN,
        Kind::Device => AF | DEVICE << 2 | UXN | PXN,
        Kind::UserCode => AF | ISH | NORMAL << 2 | AP_EL0 | AP_RO | NG | PXN,
        Kind::UserData => AF | ISH | NORMAL << 2 | AP_EL0 | NG | UXN | PXN,
        Kind::UserDataUnaccessed => ISH | NORMAL << 2 | AP_EL0 | NG | UXN | PXN,
    }
}

/// The bits of an entry's output address: 47:12 (a 48-bit physical
/// space at most).
const ADDRESS: u64 = 0x0000_ffff_ffff_f000;

/// A level 3 entry mapping the page at `frame`, or none for an address
/// that is no page.
#[must_use]
pub const fn page(frame: u64, kind: Kind) -> Option<u64> {
    if frame & !ADDRESS != 0 {
        None
    } else {
        Some(frame | leaf(kind) | PAGE_ENTRY)
    }
}

/// A level 1 (1 GiB) or level 2 (2 MiB) block entry, or none for an
/// address not aligned to the block.
#[must_use]
pub const fn block(at: u64, level: u32, kind: Kind) -> Option<u64> {
    let size = match level {
        1 => 1 << 30,
        2 => 1 << 21,
        _ => return None,
    };
    if at & !ADDRESS != 0 || !at.is_multiple_of(size) {
        None
    } else {
        Some(at | leaf(kind) | BLOCK)
    }
}

/// An entry pointing to the table at `frame`.
#[must_use]
pub const fn table(frame: u64) -> Option<u64> {
    if frame & !ADDRESS != 0 {
        None
    } else {
        Some(frame | TABLE)
    }
}

/// The index of `address` at `level` (0 to 3) of either 48-bit half,
/// or none for an address in neither or a level there is not.
#[must_use]
pub fn index(address: u64, level: u32) -> Option<usize> {
    let top = address >> VA_BITS;
    if top != 0 && top != 0xffff {
        return None;
    }
    let shift = match level {
        0 => 39,
        1 => 30,
        2 => 21,
        3 => 12,
        _ => return None,
    };
    usize::try_from((address >> shift) & 0x1ff).ok()
}

/// Memory the boot's tables are written in, by physical address.
pub trait Memory {
    /// Write `word` at `at`; false where `at` is not memory set aside
    /// for the tables.
    fn write(&mut self, at: u64, word: u64) -> bool;
    /// The word at `at`, none where it is not memory set aside.
    fn read(&self, at: u64) -> Option<u64>;
}

/// A top table made by [`user`], the only value `TTBR0_EL1` is loaded
/// with: a program's pages and nothing of the kernel's.
#[derive(Debug, PartialEq, Eq)]
pub struct Root(u64);

impl Root {
    /// The top table's physical address.
    #[must_use]
    pub const fn address(&self) -> u64 {
        self.0
    }
}

/// A top table made by [`kernel`], the only value `TTBR1_EL1` is
/// loaded with after the boot's own: the direct map, the image, the
/// devices.
#[derive(Debug, PartialEq, Eq)]
pub struct KernelRoot(u64);

impl KernelRoot {
    /// The top table's physical address.
    #[must_use]
    pub const fn address(&self) -> u64 {
        self.0
    }
}

/// Where the kernel's direct map begins: physical `at` is at
/// `DIRECT + at`, for every range the memory map calls memory and
/// nothing else (review of 0538375d5). Never run.
pub const DIRECT: u64 = 0xffff_8000_0000_0000;
/// Where the device pages the kernel uses are mapped, each at this
/// plus its physical address, which is in the first GiB: device memory,
/// never run. The entry's tables map that whole GiB here until the
/// kernel's are loaded; the kernel's map only the pages it is given
/// (the kernel's thread, on 130ebf9b5).
pub const DEVICES: u64 = 0xffff_ffff_8000_0000;
/// The bytes of physical addresses [`DEVICES`] can show.
pub const DEVICES_BYTES: u64 = 1 << 30;
/// Where the boot's tables show the GiB the device tree is in,
/// read-only, until the kernel's own are loaded.
pub const TREE: u64 = 0xffff_ffff_4000_0000;
/// The 2 MiB the image is linked in (at its `Image` offset 0x80000).
pub const KERNEL: u64 = 0xffff_ffff_c000_0000;
/// The boot's tables (`columen_arch_aarch64`'s entry): the image's
/// 2 MiB as one block that can be written and run, for the few
/// instructions until the kernel's own tables are made; `SCTLR_EL1.WXN`
/// stays off until then ([`crate::aarch64::control::BOOT`]).
pub const BOOT_IMAGE_BLOCK: u64 = AF | ISH | NORMAL << 2 | BLOCK;
/// The boot's first GiB of devices.
pub const BOOT_DEVICE_BLOCK: u64 = AF | DEVICE << 2 | UXN | PXN | BLOCK;
/// The boot's window on the device tree: read-only, never run.
pub const BOOT_TREE_BLOCK: u64 = AF | ISH | NORMAL << 2 | AP_RO | UXN | PXN | BLOCK;

const _: () = assert!(
    DEVICES >> 39 == KERNEL >> 39 && TREE >> 39 == KERNEL >> 39 && (KERNEL >> 30) & 0x1ff == 511
);

/// The image's parts, at their link addresses, and how far below them
/// they are in physical memory: physical = virtual - `delta`.
#[derive(Clone, Copy, Debug)]
pub struct Image {
    /// The kernel's code: the image's start.
    pub code: u64,
    /// Its constants.
    pub constants: u64,
    /// The page of the first program.
    pub user: u64,
    /// The trap page (`columen_abi::aarch64::TRAP_PAGE_CODE`, the rest
    /// `BRK`).
    pub trap: u64,
    /// What the kernel writes: its stacks and the tables' frames.
    pub writable: u64,
    /// The pages of it no table maps, one below each stack (A64-12): a
    /// stack that runs over faults there, and is stopped as such. Two
    /// for each core, its call stack's and its fault stack's; a page
    /// may be named more than once.
    pub guards: [u64; GUARDS],
    /// The image's end.
    pub end: u64,
    /// Link address less physical address.
    pub delta: u64,
}

impl Image {
    /// The physical address of the image's `at`.
    #[must_use]
    pub const fn physical(&self, at: u64) -> u64 {
        at.wrapping_sub(self.delta)
    }
}

/// How many guard pages an image names: two for each core.
pub const GUARDS: usize = 2 * crate::aarch64::fdt::CPUS;

/// `guards` as [`Image::guards`] holds them, the last named again in
/// the places left; none (an empty list) is the page `writable`.
#[must_use]
pub fn guards(guards: &[u64], writable: u64) -> [u64; GUARDS] {
    let last = guards.last().copied().unwrap_or(writable);
    let mut all = [last; GUARDS];
    for (to, from) in all.iter_mut().zip(guards) {
        *to = *from;
    }
    all
}

/// Where the first program goes in its space.
#[derive(Clone, Copy, Debug)]
pub struct Program {
    /// Where EL0's program runs.
    pub code: u64,
    /// The top of its stack: the page below it is its stack.
    pub stack: u64,
    /// Where EL0 has the trap page.
    pub trap: u64,
}

/// Why the tables could not be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wrong {
    /// The set-aside memory is too small.
    Room,
    /// An entry could not be made or written (an address out of place).
    Entry(u64),
}

impl core::fmt::Display for Wrong {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Wrong::Room => write!(f, "the memory set aside is too small"),
            Wrong::Entry(at) => write!(f, "an entry out of place at {at:#x}"),
        }
    }
}

/// Tables made in turn in the set-aside frames, each zeroed when taken.
pub struct Frames<'a, M: Memory> {
    memory: &'a mut M,
    next: u64,
    end: u64,
}

impl<'a, M: Memory> Frames<'a, M> {
    /// The frames from `base` to `end`, physical, in `memory`.
    pub const fn new(memory: &'a mut M, base: u64, end: u64) -> Frames<'a, M> {
        Frames {
            memory,
            next: base,
            end,
        }
    }

    fn take(&mut self) -> Result<u64, Wrong> {
        let page = self.next;
        let end = page.checked_add(PAGE).ok_or(Wrong::Room)?;
        if end > self.end || !page.is_multiple_of(PAGE) {
            return Err(Wrong::Room);
        }
        let mut word = page;
        while word < end {
            if !self.memory.write(word, 0) {
                return Err(Wrong::Entry(word));
            }
            word = word.checked_add(8).ok_or(Wrong::Room)?;
        }
        self.next = end;
        Ok(page)
    }

    fn place(table: u64, index: Option<usize>) -> Result<u64, Wrong> {
        index
            .and_then(|i| u64::try_from(i).ok())
            .and_then(|i| i.checked_mul(8))
            .and_then(|offset| table.checked_add(offset))
            .ok_or(Wrong::Entry(table))
    }

    /// The table entry `index` of `table` points to, made if there is
    /// none; refused where a leaf is.
    fn next_table(&mut self, table: u64, index: Option<usize>) -> Result<u64, Wrong> {
        let place = Self::place(table, index)?;
        let entry = self.memory.read(place).ok_or(Wrong::Entry(place))?;
        if entry & 0b11 == TABLE {
            return Ok(entry & ADDRESS);
        }
        if entry != 0 {
            return Err(Wrong::Entry(place));
        }
        let new = self.take()?;
        self.put(place, table_entry(new))?;
        Ok(new)
    }

    fn put(&mut self, place: u64, entry: Option<u64>) -> Result<(), Wrong> {
        let entry = entry.ok_or(Wrong::Entry(place))?;
        let old = self.memory.read(place).ok_or(Wrong::Entry(place))?;
        // Nothing is mapped twice.
        if old != 0 || !self.memory.write(place, entry) {
            return Err(Wrong::Entry(place));
        }
        Ok(())
    }

    /// Map the 4 KiB at virtual `at` to physical `frame`.
    fn page(&mut self, root: u64, at: u64, frame: u64, kind: Kind) -> Result<(), Wrong> {
        let l1 = self.next_table(root, index(at, 0))?;
        let l2 = self.next_table(l1, index(at, 1))?;
        let l3 = self.next_table(l2, index(at, 2))?;
        self.put(Self::place(l3, index(at, 3))?, page(frame, kind))
    }

    /// Map the 2 MiB at virtual `at` to physical `frame`.
    fn block2(&mut self, root: u64, at: u64, frame: u64, kind: Kind) -> Result<(), Wrong> {
        let l1 = self.next_table(root, index(at, 0))?;
        let l2 = self.next_table(l1, index(at, 1))?;
        self.put(Self::place(l2, index(at, 2))?, block(frame, 2, kind))
    }
}

const fn table_entry(frame: u64) -> Option<u64> {
    table(frame)
}

const TWO_MIB: u64 = 1 << 21;

use super::fdt::{self, Ranges};

/// The ranges the direct map covers: each range of `memory`, its whole
/// pages, less every page any range of `reserved` touches (a
/// speculative read there can fault on a real board: the kernel's
/// thread, on 130ebf9b5).
///
/// # Errors
/// [`fdt::Wrong::TooMany`] where more ranges would come of it than are
/// kept.
pub fn direct(memory: &Ranges, reserved: &Ranges) -> Result<Ranges, fdt::Wrong> {
    less(memory, reserved.iter())
}

/// What memory goes to the root task, as untyped: the direct map's
/// ranges less the image (its code, the stack, the tables' frames, the
/// boot's pages: `image.code` to `image.end`), the device tree's bytes
/// and the first program's file, if the loader left one, each page
/// they touch (review of c91093604, Low).
///
/// # Errors
/// As [`direct`]'s.
pub fn handed(
    direct: &Ranges,
    image: &Image,
    tree: (u64, u64),
    file: Option<(u64, u64)>,
) -> Result<Ranges, fdt::Wrong> {
    let image = (
        image.physical(image.code),
        image.end.wrapping_sub(image.code),
    );
    less(direct, [image, tree].into_iter().chain(file))
}

/// `memory`'s whole pages less every page a range of `cuts` touches.
fn less(
    memory: &Ranges,
    cuts: impl Iterator<Item = (u64, u64)> + Clone,
) -> Result<Ranges, fdt::Wrong> {
    let mut out = Ranges::none();
    for (base, bytes) in memory.iter() {
        let from = base.saturating_add(PAGE - 1) & !(PAGE - 1);
        let to = base.saturating_add(bytes) & !(PAGE - 1);
        // Cut out each reservation, lowest first; what is left of the
        // range after the last cut is kept too.
        let mut at = from;
        while at < to {
            let next = cuts
                .clone()
                .map(|(r, n)| {
                    (
                        r & !(PAGE - 1),
                        r.saturating_add(n).saturating_add(PAGE - 1) & !(PAGE - 1),
                    )
                })
                .filter(|&(r, end)| end > at && r < to)
                .min_by_key(|&(r, _)| r);
            match next {
                Some((r, end)) => {
                    if r > at {
                        out.push(at, r.saturating_sub(at))?;
                    }
                    at = end;
                }
                None => {
                    out.push(at, to.saturating_sub(at))?;
                    at = to;
                }
            }
        }
    }
    Ok(out)
}

/// Make the kernel's tables, for `TTBR1_EL1`: the direct map over each
/// range of `memory` (page-aligned, as [`direct`] makes them; 2 MiB
/// blocks where one fits and holds nothing of the image, 4 KiB pages at
/// the edges and over the image, whose pages are read-only there), the
/// image page by page at its link address with each part's rights, and
/// each range of `devices` at [`DEVICES`] as device memory. Nothing of
/// it can be run but the image's code.
///
/// # Errors
/// [`Wrong::Room`] if the frames are too few, [`Wrong::Entry`] for an
/// address that cannot be mapped, or one mapped twice.
pub fn kernel<M: Memory>(
    frames: &mut Frames<'_, M>,
    image: &Image,
    memory: impl Iterator<Item = (u64, u64)>,
    devices: &[(u64, u64)],
) -> Result<KernelRoot, Wrong> {
    let root = frames.take()?;
    let image_from = image.physical(image.code) & !(PAGE - 1);
    let image_to = image.physical(image.end);
    for (base, bytes) in memory {
        let end = base.checked_add(bytes).ok_or(Wrong::Entry(base))?;
        if !base.is_multiple_of(PAGE) || !end.is_multiple_of(PAGE) {
            return Err(Wrong::Entry(base));
        }
        let mut at = base;
        while at < end {
            let virt = DIRECT.checked_add(at).ok_or(Wrong::Entry(at))?;
            let block_end = at.checked_add(TWO_MIB).ok_or(Wrong::Entry(at))?;
            let clear_of_image = block_end <= image_from || at >= image_to;
            if at.is_multiple_of(TWO_MIB) && block_end <= end && clear_of_image {
                frames.block2(root, virt, at, Kind::KernelData)?;
                at = block_end;
            } else {
                let kind = if at >= image_from && at < image_to {
                    Kind::KernelConstant
                } else {
                    Kind::KernelData
                };
                frames.page(root, virt, at, kind)?;
                at = at.checked_add(PAGE).ok_or(Wrong::Entry(at))?;
            }
        }
    }
    for guard in image.guards {
        if !guard.is_multiple_of(PAGE) || guard < image.writable || guard >= image.end {
            return Err(Wrong::Entry(guard));
        }
    }
    let parts = [
        (image.code, image.constants, Kind::KernelCode),
        (image.constants, image.user, Kind::KernelConstant),
        (image.user, image.writable, Kind::KernelConstant),
        (image.writable, image.end, Kind::KernelData),
    ];
    for (start, end, kind) in parts {
        let mut at = start;
        while at < end {
            if image.guards.contains(&at) {
                at = at.checked_add(PAGE).ok_or(Wrong::Room)?;
                continue;
            }
            frames.page(root, at, image.physical(at), kind)?;
            at = at.checked_add(PAGE).ok_or(Wrong::Room)?;
        }
    }
    for &(base, bytes) in devices {
        let end = base.checked_add(bytes).ok_or(Wrong::Entry(base))?;
        if end > DEVICES_BYTES {
            return Err(Wrong::Entry(base));
        }
        let mut at = base & !(PAGE - 1);
        while at < end {
            frames.page(root, DEVICES.wrapping_add(at), at, Kind::Device)?;
            at = at.checked_add(PAGE).ok_or(Wrong::Entry(at))?;
        }
    }
    Ok(KernelRoot(root))
}

/// Make the first program's tables, for `TTBR0_EL1`: its code page (the
/// image's `user` page), the trap page and a page of stack taken from
/// the frames. Nothing of the kernel's (review of 0538375d5).
///
/// # Errors
/// As [`kernel`]'s.
pub fn user<M: Memory>(
    frames: &mut Frames<'_, M>,
    image: &Image,
    program: &Program,
) -> Result<Root, Wrong> {
    let root = frames.take()?;
    let stack = frames.take()?;
    let stack_page = program.stack.checked_sub(PAGE).ok_or(Wrong::Room)?;
    for at in [program.code, program.trap, stack_page] {
        if !(columen_core::MIN_USER_ADDRESS..super::registers::USER_END).contains(&at) {
            return Err(Wrong::Entry(at));
        }
    }
    frames.page(
        root,
        program.code,
        image.physical(image.user),
        Kind::UserCode,
    )?;
    frames.page(
        root,
        program.trap,
        image.physical(image.trap),
        Kind::UserCode,
    )?;
    frames.page(root, stack_page, stack, Kind::UserData)?;
    Ok(Root(root))
}

/// The plant of C-SF-1 in a program's tables: the page at `at` mapped
/// to a fresh frame, without `AF`.
///
/// # Errors
/// [`Wrong`], as for [`user`].
pub fn unaccessed<M: Memory>(
    frames: &mut Frames<'_, M>,
    root: &Root,
    at: u64,
) -> Result<(), Wrong> {
    if !(columen_core::MIN_USER_ADDRESS..super::registers::USER_END).contains(&at) {
        return Err(Wrong::Entry(at));
    }
    let frame = frames.take()?;
    frames.page(root.0, at, frame, Kind::UserDataUnaccessed)
}

/// The last-level entry the tables at `root` hold for `address`: a
/// page's, or a block's, with its address; none where nothing is
/// mapped or the tables cannot be read.
pub fn entry_at<M: Memory>(memory: &M, root: u64, address: u64) -> Option<u64> {
    let mut table = root;
    for level in 0..4 {
        let i = u64::try_from(index(address, level)?).ok()?;
        let entry = memory.read(table.checked_add(i.checked_mul(8)?)?)?;
        if entry & 1 == 0 {
            return None;
        }
        if level == 3 || entry & 0b10 == 0 {
            return Some(entry);
        }
        table = entry & ADDRESS;
    }
    None
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    const WORDS: usize = 24 * 512;
    const BASE: u64 = 0x4100_0000;

    /// The frames as an array, for the host.
    struct Fake {
        words: [u64; WORDS],
    }

    impl Memory for Fake {
        fn write(&mut self, at: u64, word: u64) -> bool {
            match self.slot(at) {
                Some(i) => {
                    self.words[i] = word;
                    true
                }
                None => false,
            }
        }
        fn read(&self, at: u64) -> Option<u64> {
            self.slot(at).map(|i| self.words[i])
        }
    }

    impl Fake {
        fn slot(&self, at: u64) -> Option<usize> {
            if at < BASE || at % 8 != 0 {
                return None;
            }
            usize::try_from((at - BASE) / 8).ok().filter(|&i| i < WORDS)
        }
    }

    fn image() -> Image {
        let code = KERNEL + 0x8_0000;
        Image {
            code,
            constants: code + 0x4000,
            user: code + 0x6000,
            trap: code + 0x7000,
            writable: code + 0x8000,
            guards: guards(&[code + 0x8000, code + 0xa000], code + 0x8000),
            end: code + 0x2f000,
            delta: code - 0x4008_0000,
        }
    }

    const PROGRAM: Program = Program {
        code: 0x8000_0000,
        stack: 0x8000_2000,
        trap: 0x8000_3000,
    };

    const UART: [(u64, u64); 1] = [(0x0900_0000, 0x1000)];

    const RAM: [(u64, u64); 2] = [(0x4000_0000, 0x4000_0000), (0x1_0000_1000, 0x40_0000)];

    /// Walk `memory`'s tables from `root` to the leaf of `address`: the
    /// leaf's bits but its address, and the address it maps to.
    fn walk(memory: &Fake, root: u64, address: u64) -> Option<(u64, u64)> {
        let mut table = root;
        for level in 0..4 {
            let i = u64::try_from(index(address, level)?).ok()?;
            let entry = memory.read(table + i * 8)?;
            if entry & 1 == 0 {
                return None;
            }
            if level == 3 || entry & 0b10 == 0 {
                let size = [0, 1 << 30, 1 << 21, PAGE][usize::try_from(level).unwrap()];
                let out = (entry & ADDRESS & !(size - 1)) | (address & (size - 1));
                return Some((entry & !ADDRESS & !0b11, out));
            }
            table = entry & ADDRESS;
        }
        None
    }

    fn made() -> (Fake, u64, u64) {
        let mut m = Fake { words: [0; WORDS] };
        let end = BASE + u64::try_from(WORDS * 8).unwrap();
        let mut frames = Frames::new(&mut m, BASE, end);
        let kernel = kernel(&mut frames, &image(), RAM.into_iter(), &UART).unwrap();
        let user = user(&mut frames, &image(), &PROGRAM).unwrap();
        (m, kernel.address(), user.address())
    }

    #[test]
    fn the_direct_map_is_memory_alone_and_never_run() {
        let (m, k, _) = made();
        let i = image();
        let at = |a| walk(&m, k, DIRECT + a);
        let data = leaf(Kind::KernelData);
        // A 2 MiB block where one fits, mapped to itself less DIRECT.
        assert_eq!(at(0x4000_0000), Some((data, 0x4000_0000)));
        assert_eq!(at(0x4060_1234), Some((data, 0x4060_1234)));
        // The image's pages: read-only through it.
        let p = i.physical(i.code);
        assert_eq!(at(p), Some((leaf(Kind::KernelConstant), p)));
        assert_eq!(
            at(i.physical(i.writable)),
            Some((leaf(Kind::KernelConstant), i.physical(i.writable)))
        );
        // The rest of the image's 2 MiB: pages, writable, not run.
        assert_eq!(at(0x4000_0000 + 0x1000), Some((data, 0x4000_1000)));
        assert_eq!(at(0x7fff_f000), Some((data, 0x7fff_f000)));
        // The second range: pages at its edges, a block between.
        assert_eq!(at(0x1_0000_1000), Some((data, 0x1_0000_1000)));
        assert_eq!(at(0x1_001f_f000), Some((data, 0x1_001f_f000)));
        assert_eq!(at(0x1_0020_0000), Some((data, 0x1_0020_0000)));
        assert_eq!(at(0x1_0040_0000), Some((data, 0x1_0040_0000)));
        // Nothing that is not memory.
        for hole in [0, 0x0900_0000, 0x8000_0000, 0x1_0000_0000, 0x1_0040_1000] {
            assert_eq!(at(hole), None, "{hole:#x}");
        }
        assert_ne!(data & PXN, 0);
        assert_ne!(data & UXN, 0);
        assert_ne!(leaf(Kind::KernelConstant) & PXN, 0);
    }

    #[test]
    fn the_image_has_each_part_s_rights_at_its_link_address() {
        let (m, k, _) = made();
        let i = image();
        let at = |a| walk(&m, k, a).map(|(bits, _)| bits);
        assert_eq!(at(i.code), Some(leaf(Kind::KernelCode)));
        assert_eq!(walk(&m, k, i.code).unwrap().1, 0x4008_0000);
        assert_eq!(at(i.constants), Some(leaf(Kind::KernelConstant)));
        assert_eq!(at(i.user), Some(leaf(Kind::KernelConstant)));
        assert_eq!(at(i.trap), Some(leaf(Kind::KernelConstant)));
        for guard in i.guards {
            assert_eq!(at(guard), None, "the page below a stack is never mapped");
            assert_eq!(at(guard + PAGE), Some(leaf(Kind::KernelData)));
        }
        assert_eq!(at(i.writable + PAGE), Some(leaf(Kind::KernelData)));
        assert_eq!(at(i.end - PAGE), Some(leaf(Kind::KernelData)));
        assert_eq!(at(i.end), None);
        assert_eq!(at(i.code - PAGE), None);
        // The devices: the pages given alone, device memory.
        assert_eq!(
            walk(&m, k, DEVICES + 0x0900_0000),
            Some((leaf(Kind::Device), 0x0900_0000))
        );
        assert_eq!(walk(&m, k, DEVICES + 0x0900_1000), None);
        assert_eq!(walk(&m, k, DEVICES + 0x0800_0000), None);
        // No program's address in the kernel's tables.
        assert_eq!(at(PROGRAM.code), None);
    }

    #[test]
    fn a_page_without_its_access_flag_is_planted_alone() {
        let mut m = Fake { words: [0; WORDS] };
        let end = BASE + u64::try_from(WORDS * 8).unwrap();
        let mut frames = Frames::new(&mut m, BASE, end);
        let root = user(&mut frames, &image(), &PROGRAM).unwrap();
        unaccessed(&mut frames, &root, 0x8000_4000).unwrap();
        assert!(unaccessed(&mut frames, &root, KERNEL).is_err());
        let r = root.address();
        let plant = entry_at(&m, r, 0x8000_4000).unwrap();
        assert_eq!(plant & AF, 0);
        assert_eq!(plant & !ADDRESS & !0b11, leaf(Kind::UserData) & !AF);
        assert_eq!(entry_at(&m, r, PROGRAM.code).unwrap() & AF, AF);
        assert_eq!(entry_at(&m, r, 0x8000_5000), None);
    }

    #[test]
    fn a_program_s_tables_hold_nothing_of_the_kernel() {
        let (m, k, u) = made();
        let i = image();
        let at = |a| walk(&m, u, a);
        assert_eq!(
            at(PROGRAM.code),
            Some((leaf(Kind::UserCode), i.physical(i.user)))
        );
        assert_eq!(
            at(PROGRAM.trap),
            Some((leaf(Kind::UserCode), i.physical(i.trap)))
        );
        let (bits, _) = at(PROGRAM.stack - PAGE).unwrap();
        assert_eq!(bits, leaf(Kind::UserData));
        assert_eq!(at(PROGRAM.stack), None);
        // Nothing but the program's three pages: no identity of the
        // image, no device, no direct map.
        for kernel in [
            i.physical(i.code),
            0x0900_0000,
            i.code,
            DIRECT + 0x4000_0000,
        ] {
            assert_eq!(at(kernel), None, "{kernel:#x}");
        }
        // Exactly one entry in the top table, the first.
        let used = (0..512)
            .filter(|&n| m.read(u + n * 8).unwrap() != 0)
            .count();
        assert_eq!(used, 1);
        assert_ne!(k, u);
    }

    #[test]
    fn what_cannot_be_made_is_refused() {
        let mut m = Fake { words: [0; WORDS] };
        let end = BASE + u64::try_from(WORDS * 8).unwrap();
        // Two ranges over the same memory: mapped twice, refused.
        let mut frames = Frames::new(&mut m, BASE, end);
        let twice = [(0x4000_0000, 0x20_0000), (0x4000_0000, 0x20_0000)];
        assert!(matches!(
            kernel(&mut frames, &image(), twice.into_iter(), &[]),
            Err(Wrong::Entry(_))
        ));
        // Too few frames.
        let mut frames = Frames::new(&mut m, BASE, BASE + 3 * PAGE);
        assert_eq!(
            kernel(&mut frames, &image(), RAM.into_iter(), &[]),
            Err(Wrong::Room)
        );
        // A range not of whole pages; a device beyond the first GiB.
        let mut frames = Frames::new(&mut m, BASE, end);
        let odd = [(0x4000_0800, 0x1000)];
        assert!(kernel(&mut frames, &image(), odd.into_iter(), &[]).is_err());
        let mut frames = Frames::new(&mut m, BASE, end);
        let far = [(0x4000_0000, 0x1000)];
        assert!(kernel(&mut frames, &image(), core::iter::empty(), &far).is_err());
        // A guard page outside what is written.
        let mut frames = Frames::new(&mut m, BASE, end);
        let unguarded = Image {
            guards: guards(&[image().writable - PAGE, image().writable], 0),
            ..image()
        };
        assert!(kernel(&mut frames, &unguarded, RAM.into_iter(), &[]).is_err());
        // A program in the upper half, or at 0.
        let mut frames = Frames::new(&mut m, BASE, end);
        let high = Program {
            code: DIRECT,
            ..PROGRAM
        };
        assert!(user(&mut frames, &image(), &high).is_err());
        let low = Program { code: 0, ..PROGRAM };
        assert!(user(&mut frames, &image(), &low).is_err());
    }

    #[test]
    fn reservations_come_out_of_the_direct_map() {
        let mut memory = Ranges::none();
        memory.push(0x4000_0000, 0x4000_0000).unwrap();
        memory.push(0x1_0000_0800, 0x2000).unwrap();
        let mut reserved = Ranges::none();
        reserved.push(0x4800_0100, 0x10).unwrap();
        reserved.push(0x4000_0000, 0x1000).unwrap();
        reserved.push(0x7fff_f000, 0x2000).unwrap();
        let d = direct(&memory, &reserved).unwrap();
        let got: [(u64, u64); 3] = [
            d.iter().next().unwrap(),
            d.iter().nth(1).unwrap(),
            d.iter().nth(2).unwrap(),
        ];
        assert_eq!(
            got,
            [
                (0x4000_1000, 0x4800_0000 - 0x4000_1000),
                (0x4800_1000, 0x7fff_f000 - 0x4800_1000),
                (0x1_0000_1000, 0x1000),
            ]
        );
        assert_eq!(d.iter().count(), 3);
    }

    #[test]
    fn the_image_and_the_tree_are_never_handed_out() {
        let mut memory = Ranges::none();
        memory.push(0x4000_0000, 0x4000_0000).unwrap();
        let i = image();
        let tree = (0x7fe0_0010, 0x10_0000);
        let file = (0x7f00_0800, 0x2000);
        let free = handed(&memory, &i, tree, Some(file)).unwrap();
        let (from, to) = (i.physical(i.code), i.physical(i.end));
        for (base, bytes) in free.iter() {
            let end = base + bytes;
            assert!(end <= from || base >= to, "{base:#x} holds the image");
            assert!(
                end <= 0x7fe0_0000 || base >= 0x7ff0_1000,
                "{base:#x} holds the tree"
            );
            assert!(
                end <= 0x7f00_0000 || base >= 0x7f00_3000,
                "{base:#x} holds the file"
            );
        }
        let total: u64 = free.iter().map(|(_, n)| n).sum();
        assert_eq!(total, 0x4000_0000 - (to - from) - 0x10_1000 - 0x3000);
    }

    #[test]
    fn tcr_has_both_halves_walked() {
        let t = tcr(2).value();
        assert_eq!(t & 0x3f, TSZ);
        assert_eq!((t >> 16) & 0x3f, TSZ);
        assert_eq!(t & 1 << 23, 0, "EPD1 is 0");
        assert_eq!((t >> 30) & 0b11, 0b10, "TG1 4 KiB");
        assert_eq!((t >> 32) & 0b111, 2);
        assert_eq!((tcr(9).value() >> 32) & 0b111, 0b110);
    }

    #[test]
    fn indexes_of_either_half() {
        assert_eq!(index(KERNEL, 0), Some(511));
        assert_eq!(index(KERNEL, 1), Some(511));
        assert_eq!(index(DEVICES, 1), Some(510));
        assert_eq!(index(TREE, 1), Some(509));
        assert_eq!(index(DIRECT, 0), Some(256));
        assert_eq!(index(1 << 48, 0), None);
    }
}
