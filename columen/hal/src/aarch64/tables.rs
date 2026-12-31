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
/// shareable write-back walks, `EPD1 = 1` (no upper half yet: the boot
/// runs identity-mapped), `IPS` from `ID_AA64MMFR0_EL1.PARange`,
/// `TBI0 = 0` (review rule A64-4), `AS = 0` (8-bit ASIDs, which every
/// processor has).
#[must_use]
pub const fn tcr(pa_range: u64) -> Tcr {
    let walks = 0b11 << 12 | 0b01 << 10 | 0b01 << 8; // SH0, ORGN0, IRGN0
    let upper = 0b10 << 30 | 1 << 23 | TSZ << 16; // TG1 = 4 KiB, EPD1, T1SZ
    let ips = if pa_range > 0b110 { 0b110 } else { pa_range };
    Tcr(TSZ | walks | upper | ips << 32)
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

/// The index of `address` at `level` (0 to 3) of a 48-bit space, or
/// none for an address beyond it or a level there is not.
#[must_use]
pub fn index(address: u64, level: u32) -> Option<usize> {
    if address >> VA_BITS != 0 {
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

/// Memory the boot's first tables are written in.
pub trait Memory {
    /// Write `word` at `at`; false where `at` is not memory set aside
    /// for the tables.
    fn write(&mut self, at: u64, word: u64) -> bool;
}

/// A top table made by [`make`], the only value `TTBR0_EL1` is loaded
/// with: its mappings are the ones decided here, each with its rights.
#[derive(Debug, PartialEq, Eq)]
pub struct Root(u64);

impl Root {
    /// The top table's physical address.
    #[must_use]
    pub const fn address(&self) -> u64 {
        self.0
    }
}

/// Where the image's parts are, from its linker script, and where its
/// first program goes.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    /// The kernel's code: the image's start.
    pub code: u64,
    /// Its constants.
    pub constants: u64,
    /// The page of the first program.
    pub user: u64,
    /// The trap page (`columen_abi::aarch64::TRAP_PAGE_CODE`, the rest
    /// `BRK`).
    pub trap: u64,
    /// What the kernel writes: its stack and the tables' frames.
    pub writable: u64,
    /// The image's end.
    pub end: u64,
    /// The frames set aside for the tables, start.
    pub frames: u64,
    /// And end.
    pub frames_end: u64,
    /// Where EL0's program runs.
    pub user_code: u64,
    /// The top of its stack: the page below it is its stack.
    pub user_stack: u64,
    /// Where EL0 has the trap page.
    pub user_trap: u64,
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

/// Pages taken in turn from the set-aside memory, each zeroed.
struct Taker<'a, M: Memory> {
    memory: &'a mut M,
    next: u64,
    end: u64,
}

impl<M: Memory> Taker<'_, M> {
    fn take(&mut self) -> Result<u64, Wrong> {
        let page = self.next;
        let end = page.checked_add(PAGE).ok_or(Wrong::Room)?;
        if end > self.end {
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

    /// Write entry `index` of the table at `table`.
    fn set(&mut self, table: u64, index: Option<usize>, entry: Option<u64>) -> Result<(), Wrong> {
        let place = index
            .and_then(|i| u64::try_from(i).ok())
            .and_then(|i| i.checked_mul(8))
            .and_then(|offset| table.checked_add(offset))
            .ok_or(Wrong::Entry(table))?;
        let entry = entry.ok_or(Wrong::Entry(place))?;
        if self.memory.write(place, entry) {
            Ok(())
        } else {
            Err(Wrong::Entry(place))
        }
    }
}

/// Make the boot core's first tables in `memory`, at `layout.frames`:
/// the first GiB (devices) as device memory, the image page by page with
/// each part's rights (code [`Kind::KernelCode`], constants and the
/// program's page [`Kind::KernelConstant`], the rest
/// [`Kind::KernelData`]), and EL0's program and one page of stack.
///
/// # Errors
/// [`Wrong::Room`] if the frames are too few, [`Wrong::Entry`] for an
/// address that cannot be mapped or written.
pub fn make<M: Memory>(memory: &mut M, layout: &Layout) -> Result<Root, Wrong> {
    let mut t = Taker {
        memory,
        next: layout.frames,
        end: layout.frames_end,
    };
    let l0 = t.take()?;
    let l1 = t.take()?;
    let l2 = t.take()?;
    let l3 = t.take()?;
    let user_l2 = t.take()?;
    let user_l3 = t.take()?;
    let user_stack = t.take()?;

    t.set(l0, index(0, 0), table(l1))?;
    // The first GiB: devices.
    t.set(l1, index(0, 1), block(0, 1, Kind::Device))?;
    // The image, in one 2 MiB block's span.
    let span = layout.code & !((1 << 21) - 1);
    if layout.end.saturating_sub(span) > 1 << 21 {
        return Err(Wrong::Entry(layout.end));
    }
    t.set(l1, index(span, 1), table(l2))?;
    t.set(l2, index(span, 2), table(l3))?;
    let parts = [
        (layout.code, layout.constants, Kind::KernelCode),
        (layout.constants, layout.user, Kind::KernelConstant),
        (layout.user, layout.writable, Kind::KernelConstant),
        (layout.writable, layout.end, Kind::KernelData),
    ];
    for (start, end, kind) in parts {
        let mut at = start;
        while at < end {
            t.set(l3, index(at, 3), page(at, kind))?;
            at = at.checked_add(PAGE).ok_or(Wrong::Room)?;
        }
    }
    // EL0's program and stack.
    if index(layout.user_code, 1) == index(span, 1) || index(layout.user_code, 0) != Some(0) {
        return Err(Wrong::Entry(layout.user_code));
    }
    t.set(l1, index(layout.user_code, 1), table(user_l2))?;
    t.set(user_l2, index(layout.user_code, 2), table(user_l3))?;
    t.set(
        user_l3,
        index(layout.user_code, 3),
        page(layout.user, Kind::UserCode),
    )?;
    if index(layout.user_trap, 2) != index(layout.user_code, 2)
        || layout.user_trap == layout.user_code
    {
        return Err(Wrong::Entry(layout.user_trap));
    }
    t.set(
        user_l3,
        index(layout.user_trap, 3),
        page(layout.trap, Kind::UserCode),
    )?;
    let stack_page = layout.user_stack.checked_sub(PAGE).ok_or(Wrong::Room)?;
    if index(stack_page, 2) != index(layout.user_code, 2)
        || stack_page == layout.user_code
        || stack_page == layout.user_trap
    {
        return Err(Wrong::Entry(stack_page));
    }
    t.set(
        user_l3,
        index(stack_page, 3),
        page(user_stack, Kind::UserData),
    )?;
    Ok(Root(l0))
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

    /// The frames as an array, for the host: from `base` to `end`.
    struct Fake {
        words: [u64; WORDS],
        base: u64,
        end: u64,
    }

    impl Fake {
        fn new(l: &Layout) -> Fake {
            Fake {
                words: [0; WORDS],
                base: l.frames,
                end: l.frames_end,
            }
        }

        fn get(&self, at: u64) -> Option<u64> {
            let i = usize::try_from((at - self.base) / 8).ok()?;
            self.words.get(i).copied()
        }
    }

    impl Memory for Fake {
        fn write(&mut self, at: u64, word: u64) -> bool {
            if at < self.base || at >= self.end || at % 8 != 0 {
                return false;
            }
            let i = usize::try_from((at - self.base) / 8).unwrap();
            self.words[i] = word;
            true
        }
    }

    fn layout() -> Layout {
        Layout {
            code: 0x4008_0000,
            constants: 0x4008_4000,
            user: 0x4008_6000,
            trap: 0x4008_7000,
            writable: 0x4008_8000,
            end: 0x400a_f000,
            frames: 0x4009_7000,
            frames_end: 0x400a_f000,
            user_code: 0x8000_0000,
            user_stack: 0x8000_2000,
            user_trap: 0x8000_3000,
        }
    }

    /// Walk `memory`'s tables from `root` to the leaf of `address`.
    fn walk(memory: &Fake, root: &Root, address: u64) -> Option<u64> {
        let mut table = root.address();
        for level in 0..4 {
            let i = u64::try_from(index(address, level)?).ok()?;
            let entry = memory.get(table + i * 8)?;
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

    #[test]
    fn the_tables_map_each_part_with_its_rights() {
        let l = layout();
        let mut m = Fake::new(&l);
        let root = make(&mut m, &l).unwrap();
        assert_eq!(root.address(), l.frames);
        let leaf_of = |a| walk(&m, &root, a).unwrap() & !ADDRESS & !0b11;
        assert_eq!(leaf_of(l.code), leaf(Kind::KernelCode));
        assert_eq!(leaf_of(l.constants), leaf(Kind::KernelConstant));
        assert_eq!(leaf_of(l.user), leaf(Kind::KernelConstant));
        assert_eq!(leaf_of(l.writable), leaf(Kind::KernelData));
        assert_eq!(leaf_of(0x0900_0000), leaf(Kind::Device));
        assert_eq!(leaf_of(l.user_code), leaf(Kind::UserCode));
        assert_eq!(walk(&m, &root, l.user_code).unwrap() & ADDRESS, l.user);
        assert_eq!(leaf_of(l.user_stack - PAGE), leaf(Kind::UserData));
        assert_eq!(leaf_of(l.user_trap), leaf(Kind::UserCode));
        assert_eq!(walk(&m, &root, l.user_trap).unwrap() & ADDRESS, l.trap);
        assert_eq!(leaf_of(l.trap), leaf(Kind::KernelConstant));
        assert_eq!(walk(&m, &root, l.end), None);
        assert_eq!(walk(&m, &root, l.user_stack), None);
    }

    #[test]
    fn too_few_frames_or_a_clash_is_refused() {
        let mut l = layout();
        l.frames_end = l.frames + 3 * PAGE;
        let mut m = Fake::new(&l);
        assert_eq!(make(&mut m, &l), Err(Wrong::Room));
        let mut l = layout();
        l.user_code = 0x4010_0000;
        let mut m = Fake::new(&l);
        assert!(make(&mut m, &l).is_err());
    }

    #[test]
    fn mair_matches_the_indices() {
        assert_eq!((MAIR >> (NORMAL * 8)) & 0xff, 0xff);
        assert_eq!((MAIR >> (DEVICE * 8)) & 0xff, 0x04);
    }

    #[test]
    fn nothing_is_writable_and_executable() {
        for kind in [
            Kind::KernelCode,
            Kind::KernelData,
            Kind::KernelConstant,
            Kind::Device,
            Kind::UserCode,
            Kind::UserData,
        ] {
            let bits = leaf(kind);
            let writable = bits & AP_RO == 0;
            let runs_el1 = bits & PXN == 0;
            let runs_el0 = bits & UXN == 0;
            assert!(!(writable && (runs_el1 || runs_el0)), "{kind:?}");
            assert_ne!(bits & AF, 0, "{kind:?}");
        }
    }

    #[test]
    fn the_kernel_never_runs_what_el0_can_reach() {
        for kind in [Kind::UserCode, Kind::UserData] {
            let bits = leaf(kind);
            assert_ne!(bits & AP_EL0, 0);
            assert_ne!(bits & PXN, 0);
            assert_ne!(bits & NG, 0);
        }
        for kind in [
            Kind::KernelCode,
            Kind::KernelData,
            Kind::KernelConstant,
            Kind::Device,
        ] {
            assert_eq!(leaf(kind) & AP_EL0, 0);
            assert_ne!(leaf(kind) & UXN, 0);
        }
    }

    #[test]
    fn addresses_are_checked() {
        assert_eq!(
            page(0x4008_0000, Kind::KernelCode).map(|e| e & ADDRESS),
            Some(0x4008_0000)
        );
        assert_eq!(page(0x4008_0001, Kind::KernelCode), None);
        assert_eq!(page(1 << 48, Kind::KernelCode), None);
        assert!(block(0x4000_0000, 1, Kind::KernelData).is_some());
        assert_eq!(block(0x4020_0000, 1, Kind::KernelData), None);
        assert!(block(0x4020_0000, 2, Kind::KernelData).is_some());
        assert_eq!(block(0x4000_0000, 3, Kind::KernelData), None);
        assert_eq!(table(0x1001), None);
    }

    #[test]
    fn indices_split_a_48_bit_address() {
        let a = 0x8040_2030_4000u64;
        assert_eq!(index(a, 0), Some(0x100));
        assert_eq!(index(a, 1), Some(0x100));
        assert_eq!(index(a, 2), Some(0x101));
        assert_eq!(index(a, 3), Some(0x104));
        assert_eq!(index(1 << 48, 0), None);
        assert_eq!(index(0, 4), None);
    }

    #[test]
    fn tcr_has_tbi0_clear_and_ips_from_parange() {
        // Vaahana's HVF guest: PARange 2 (40 bits).
        let t = tcr(2).value();
        assert_eq!(t & 0x3f, 16);
        assert_eq!((t >> 16) & 0x3f, 16);
        assert_eq!(t & 1 << 37, 0, "TBI0");
        assert_eq!((t >> 32) & 0b111, 2);
        assert_eq!((t >> 14) & 0b11, 0, "TG0 = 4 KiB");
        assert_ne!(t & 1 << 23, 0, "EPD1");
        assert_eq!((tcr(0xf).value() >> 32) & 0b111, 0b110);
    }
}
