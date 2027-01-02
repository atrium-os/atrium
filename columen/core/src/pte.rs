//! The form of a translation table (design decision C-D4): what the
//! processor reads, and what the kernel keeps beside it.
//!
//! A `PageTable` object is two pages. The first is the table itself,
//! 512 entries in the processor's format, and only the kernel writes
//! it. The second has one word per entry: the header of the table
//! object installed there, or zero. A walk needs it because an entry
//! holds the address of the next table's page, and a table's record
//! (where it is installed, how much it holds) is in its header, which
//! lies elsewhere (C-D1). With it the kernel walks by its own words
//! and never has to read an entry back as anything but "empty or not",
//! but for one question: what a program may do at an address now
//! ([`crate::Kernel::reaches_now`]).
//!
//! The entry's bits are the processor's ([`Architecture`]): x86-64's,
//! and arm64's with the 4 KiB granule, which has the same shape (512
//! entries, four levels). The memory a kernel runs on says which
//! ([`crate::Mem::Arch`]), so both are built and tested on any host.
//!
//! A table installed in a DMA domain is read by the IOMMU, in its own
//! format ([`Format::Iommu`]): AMD's (AMD-Vi), four levels, the first
//! hardware (kernel spec §15). Same shape, other bits: an entry says
//! how many levels lie below it, and has a read and a write permission
//! instead of user, writable and no-execute. Which format a table has
//! is decided by where it is installed, and a table is installed only
//! while it is empty, so no entry is ever read in the other format.

use crate::mem::Phys;
use columen_abi::{Access, MAX_TABLE_LEVELS};
use core::fmt::Debug;

/// Entries in one table.
pub const TABLE_ENTRIES: u64 = 512;
/// The first entry of a top table that is the kernel's: entries from
/// here on are the same in every top table of an address space.
pub const KERNEL_HALF: u64 = 256;
/// What the kernel's own word beside entry [`KERNEL_HALF`] holds in a
/// table that has the kernel's half. No header is at this address.
pub const KERNEL_HALF_MARK: u64 = 1;
const _: () = assert!(KERNEL_HALF * 2 == TABLE_ENTRIES);
/// Address bits one level translates.
const INDEX_BITS: u32 = 9;
/// Address bits below the last level: one page.
const PAGE_BITS: u32 = 12;
/// The bits an address of four levels has.
pub(crate) const LEVELS_BITS: u32 = 48;
const _: () = assert!(LEVELS_BITS == PAGE_BITS + INDEX_BITS * 4 && TABLE_ENTRIES == 512);

/// What a processor's translation tables are like, as far as the
/// kernel proper has to know. Nothing is made of these types: they
/// name a choice.
pub trait Architecture: Copy + Clone + PartialEq + Eq + Debug + Default {
    /// Addresses below `2^USER_BITS` are the user's (kernel spec
    /// §3.6).
    const USER_BITS: u32 = if Self::KERNEL_HALF {
        LEVELS_BITS - 1
    } else {
        LEVELS_BITS
    };
    /// Whether the upper half of the top table of every address space
    /// is the kernel's, the same in each. Where it is not, the
    /// kernel's own mappings hang from another root, and all of a top
    /// table is the user's.
    const KERNEL_HALF: bool;
    /// What a processor sets by itself in an entry it walks through
    /// or writes by. The kernel reads none of it.
    const USED: u64;
    /// The entry that points to the table whose first page is at
    /// `page`. Access is decided at the last level: every right of a
    /// user is open here.
    fn table_entry(page: Phys) -> u64;
    /// The entry that maps the page at `page`, in a table at `level`:
    /// for a user, readable, writable if `write`, executable if
    /// `exec`. A page is never both; the kernel's rules see to that
    /// before this is called.
    fn leaf_entry(page: u64, level: u8, write: bool, exec: bool, uncached: bool) -> u64;
    /// Whether an entry [`Architecture::leaf_entry`] made lets a user
    /// do `access`. Nought lets nobody do anything.
    fn allows(entry: u64, access: Access) -> bool;
}

/// x86-64 with four levels.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct X86_64;

/// arm64 with four levels of the 4 KiB granule.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Aarch64;
/// No frame is mapped below this address: the first 64 KiB of every
/// address space stay empty, so that a null pointer with a small
/// offset, the kernel's included, never reads what a user put there
/// (review finding C-K2b-3). Boot also requires the processor to
/// refuse kernel access to user pages; this holds without it.
pub const MIN_USER_ADDRESS: u64 = 1 << 16;

const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
/// The uncached memory type, by the two bits that select entry 3 of the
/// page attribute table, which is "uncacheable" from reset on. The
/// architecture code must leave entry 3 as it is: a memory type added
/// later (write-combining) takes another entry (review note C-K2b-1;
/// a large page would also carry its attribute-table bit at bit 12,
/// which stays 0 here).
const UNCACHED: u64 = (1 << 3) | (1 << 4);
/// In an entry above the last level: this is a page, not a table.
const LARGE: u64 = 1 << 7;
/// Means "not executable" only while the processor's no-execute
/// feature is switched on; with it off the bit is reserved and every
/// entry that has it faults. Boot switches it on and checks that it
/// is (review note C-K2b-2).
const NO_EXECUTE: u64 = 1 << 63;

/// The level whose entries are large pages: one above the last.
pub(crate) const LARGE_LEVEL: u8 = MAX_TABLE_LEVELS - 1;

/// How many address bits lie below one entry of a table at `level`
/// (1 for the top table): 39, 30, 21, 12.
pub(crate) fn span_bits(level: u8) -> Option<u32> {
    if level == 0 || level > MAX_TABLE_LEVELS {
        return None;
    }
    let below = u32::from(MAX_TABLE_LEVELS.checked_sub(level)?);
    below.checked_mul(INDEX_BITS)?.checked_add(PAGE_BITS)
}

/// How many bits of addresses go through one table at `level`: what an
/// entry of the level above stands for, and everything for the top one.
pub(crate) fn table_bits(level: u8) -> Option<u8> {
    let entries = span_bits(level)?.checked_add(INDEX_BITS)?;
    u8::try_from(entries).ok()
}

/// The index of the entry for `vaddr` in a table at `level`.
pub(crate) fn index(vaddr: u64, level: u8) -> Option<u64> {
    Some(vaddr.checked_shr(span_bits(level)?)? & TABLE_ENTRIES.checked_sub(1)?)
}

/// Who reads a table: a processor, or the IOMMU on behalf of a device.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Format {
    /// An address space's table.
    Cpu,
    /// A DMA domain's table.
    Iommu,
}

/// Address bits a device's address has: the whole of four levels.
pub const DMA_BITS: u32 = 48;
const _: () = assert!(DMA_BITS == PAGE_BITS + INDEX_BITS * 4);

const IOMMU_PRESENT: u64 = 1;
/// Bits 9 to 11: how many levels of table lie below this entry; 0 in
/// an entry that maps a page of the size of its level.
const IOMMU_NEXT_LEVEL_SHIFT: u32 = 9;
const IOMMU_READ: u64 = 1 << 61;
const IOMMU_WRITE: u64 = 1 << 62;

/// Device addresses the IOMMU does not translate, whatever the tables
/// say: a write there is an interrupt message, and the range below
/// 1 TiB is the bus's own (AMD-Vi). Nothing is mapped in either, so
/// that no driver believes it has memory there.
const DMA_HOLES: [(u64, u64); 2] = [
    (0xfee0_0000, 0xfef0_0000),
    (0xfd_0000_0000, 0x100_0000_0000),
];

impl Format {
    /// The format of a DMA domain's tables, or of an address space's.
    pub(crate) fn of(dma: bool) -> Format {
        if dma {
            Format::Iommu
        } else {
            Format::Cpu
        }
    }

    /// Whether `vaddr` is an address this kind of space has and the
    /// first one an entry of a table at `level` covers.
    pub(crate) fn starts_entry<A: Architecture>(self, vaddr: u64, level: u8) -> bool {
        let bits = match self {
            Format::Cpu => A::USER_BITS,
            Format::Iommu => DMA_BITS,
        };
        let Some(span) = span_bits(level) else {
            return false;
        };
        let low = 1u64.checked_shl(span).map(|s| s.wrapping_sub(1));
        vaddr.checked_shr(bits) == Some(0) && low.is_some_and(|low| vaddr & low == 0)
    }

    /// Whether a frame of `size` bytes may be mapped at `vaddr`, as far
    /// as the address goes: not in the first 64 KiB of an address
    /// space, not in a range the IOMMU does not translate.
    pub(crate) fn may_hold(self, vaddr: u64, size: u64) -> bool {
        match self {
            Format::Cpu => vaddr >= MIN_USER_ADDRESS,
            Format::Iommu => {
                let end = vaddr.saturating_add(size);
                DMA_HOLES
                    .iter()
                    .all(|(from, to)| end <= *from || vaddr >= *to)
            }
        }
    }

    /// The entry that points to a table of `level` (2 to 4) whose
    /// first page is at `page`. Access is decided at the last level, so
    /// every right is open here.
    pub(crate) fn table_entry<A: Architecture>(self, page: Phys, level: u8) -> Option<u64> {
        match self {
            Format::Cpu => Some(A::table_entry(page)),
            Format::Iommu => {
                // Levels at and below the table pointed to.
                let below = MAX_TABLE_LEVELS.checked_add(1)?.checked_sub(level)?;
                if !(1..MAX_TABLE_LEVELS).contains(&below) {
                    return None;
                }
                Some(
                    page.raw()
                        | IOMMU_PRESENT
                        | IOMMU_READ
                        | IOMMU_WRITE
                        | u64::from(below).checked_shl(IOMMU_NEXT_LEVEL_SHIFT)?,
                )
            }
        }
    }

    /// The entry that maps the page at `page` in a table at `level`. A
    /// device reads it, writes it if `write`, and never runs it; a
    /// page of the level's own size has no level below it.
    pub(crate) fn leaf_entry<A: Architecture>(
        self,
        page: u64,
        level: u8,
        write: bool,
        exec: bool,
        uncached: bool,
    ) -> u64 {
        match self {
            Format::Cpu => A::leaf_entry(page, level, write, exec, uncached),
            Format::Iommu => {
                let mut entry = page | IOMMU_PRESENT | IOMMU_READ;
                if write {
                    entry |= IOMMU_WRITE;
                }
                entry
            }
        }
    }
}

impl Architecture for X86_64 {
    const KERNEL_HALF: bool = true;
    /// Accessed, and dirty.
    const USED: u64 = 1 << 5 | 1 << 6;

    fn table_entry(page: Phys) -> u64 {
        page.raw() | PRESENT | WRITABLE | USER
    }

    fn leaf_entry(page: u64, level: u8, write: bool, exec: bool, uncached: bool) -> u64 {
        let mut entry = page | PRESENT | USER;
        if write {
            entry |= WRITABLE;
        }
        if !exec {
            entry |= NO_EXECUTE;
        }
        if uncached {
            entry |= UNCACHED;
        }
        if level < MAX_TABLE_LEVELS {
            entry |= LARGE;
        }
        entry
    }

    fn allows(entry: u64, access: Access) -> bool {
        entry & (PRESENT | USER) == PRESENT | USER
            && match access {
                Access::Read => true,
                Access::Write => entry & WRITABLE != 0,
                Access::Exec => entry & NO_EXECUTE == 0,
            }
    }
}

/// arm64's bits (Arm ARM, VMSAv8-64 descriptors, first stage of
/// EL1&0, 4 KiB granule).
mod arm {
    /// There is something here.
    pub(super) const VALID: u64 = 1;
    /// A table, or at the last level a page; without it, above the
    /// last level, a block.
    pub(super) const TABLE_OR_PAGE: u64 = 1 << 1;
    /// A device's registers; without it, ordinary memory.
    pub(super) const DEVICE: u64 = super::Aarch64::DEVICE_MEMORY << 2;
    const _: () = assert!(super::Aarch64::ORDINARY_MEMORY == 0);
    /// EL0 may reach it.
    pub(super) const USER: u64 = 1 << 6;
    pub(super) const READ_ONLY: u64 = 1 << 7;
    /// Shared by all processors.
    pub(super) const INNER_SHAREABLE: u64 = 3 << 8;
    /// The access flag. The kernel sets it, so that no processor has
    /// to and none faults for want of it.
    pub(super) const ACCESSED: u64 = 1 << 10;
    /// Belongs to one address space.
    pub(super) const NOT_GLOBAL: u64 = 1 << 11;
    /// The kernel never runs it.
    pub(super) const KERNEL_NEVER_RUNS: u64 = 1 << 53;
    /// Nor a program.
    pub(super) const USER_NEVER_RUNS: u64 = 1 << 54;
    /// In an entry that points to a table: the kernel runs nothing
    /// beneath it.
    pub(super) const KERNEL_NEVER_RUNS_BENEATH: u64 = 1 << 59;
}

impl Aarch64 {
    /// Which of the memory attributes the hardware layer sets
    /// (`MAIR_EL1`) an entry for ordinary memory names.
    pub const ORDINARY_MEMORY: u64 = 0;
    /// And one for a device's registers.
    pub const DEVICE_MEMORY: u64 = 1;
}

impl Architecture for Aarch64 {
    const KERNEL_HALF: bool = false;
    /// The hardware's own marking stays off (`TCR_EL1.HA` and `HD`).
    const USED: u64 = 0;

    fn table_entry(page: Phys) -> u64 {
        page.raw() | arm::VALID | arm::TABLE_OR_PAGE | arm::KERNEL_NEVER_RUNS_BENEATH
    }

    fn leaf_entry(page: u64, level: u8, write: bool, exec: bool, uncached: bool) -> u64 {
        let mut entry = page
            | arm::VALID
            | arm::USER
            | arm::INNER_SHAREABLE
            | arm::ACCESSED
            | arm::NOT_GLOBAL
            | arm::KERNEL_NEVER_RUNS;
        if !write {
            entry |= arm::READ_ONLY;
        }
        if !exec {
            entry |= arm::USER_NEVER_RUNS;
        }
        if uncached {
            entry |= arm::DEVICE;
        }
        if level == MAX_TABLE_LEVELS {
            entry |= arm::TABLE_OR_PAGE;
        }
        entry
    }

    fn allows(entry: u64, access: Access) -> bool {
        entry & (arm::VALID | arm::USER) == arm::VALID | arm::USER
            && match access {
                Access::Read => true,
                Access::Write => entry & arm::READ_ONLY == 0,
                Access::Exec => entry & arm::USER_NEVER_RUNS == 0,
            }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// What an entry lets a program do is what it was made for, on
    /// both architectures, and an empty one nothing.
    #[test]
    fn an_entry_allows_what_it_was_made_for() {
        fn all<A: Architecture>() {
            for flags in 0u8..8 {
                let [write, exec, uncached] = [1, 2, 4].map(|bit| flags & bit != 0);
                for level in 2..=4 {
                    let entry = A::leaf_entry(0x4000_0000, level, write, exec, uncached);
                    let can = [Access::Read, Access::Write, Access::Exec]
                        .map(|access| A::allows(entry, access));
                    assert_eq!(can, [true, write, exec], "{entry:#x}");
                }
            }
            for access in [Access::Read, Access::Write, Access::Exec] {
                assert!(!A::allows(0, access));
            }
        }
        all::<X86_64>();
        all::<Aarch64>();
    }

    /// An entry that is not of one address space alone would outlive
    /// the forgetting of that space and be found from another
    /// (review finding A64-4).
    #[test]
    fn every_entry_of_a_program_on_arm64_is_of_one_space_and_never_the_kernels_to_run() {
        for flags in 0u8..8 {
            let [write, exec, uncached] = [1, 2, 4].map(|bit| flags & bit != 0);
            for level in 2..=4 {
                let entry = Aarch64::leaf_entry(0x4000_0000, level, write, exec, uncached);
                assert_eq!(entry & (1 << 11), 1 << 11, "of every space");
                assert_eq!(entry & (1 << 10), 1 << 10, "faults at its first use");
                assert_eq!(entry & (1 << 53), 1 << 53, "the kernel may run it");
                assert_eq!(entry & (1 << 6), 1 << 6, "not the program's");
                assert_eq!(entry & (1 << 7) == 0, write);
                assert_eq!(entry & (1 << 54) == 0, exec);
                assert_eq!(entry & (1 << 2) != 0, uncached);
                assert_eq!(entry & 3, if level == 4 { 3 } else { 1 });
            }
        }
        let table = Aarch64::table_entry(Phys::new(0x7000).unwrap());
        assert_eq!(table, 0x7003 | 1 << 59);
    }

    #[test]
    fn an_address_splits_into_four_indexes_and_only_user_addresses_start_an_entry() {
        let v = (5u64 << 39) | (6 << 30) | (7 << 21) | (8 << 12);
        assert_eq!([1, 2, 3, 4].map(|l| index(v, l).unwrap()), [5, 6, 7, 8]);
        assert_eq!(index(v, 0), None);
        assert_eq!(index(v, 5), None);
        assert_eq!(
            [1, 2, 3, 4].map(|l| span_bits(l).unwrap()),
            [39, 30, 21, 12]
        );
        assert!(Format::Cpu.starts_entry::<X86_64>(v, 4));
        assert!(!Format::Cpu.starts_entry::<X86_64>(v, 3));
        assert!(Format::Cpu.starts_entry::<X86_64>(5 << 39, 1));
        assert!(!Format::Cpu.starts_entry::<X86_64>(v | 8, 4));
        // The last user address of the top table, and the first that is
        // not.
        assert!(Format::Cpu.starts_entry::<X86_64>(255 << 39, 1));
        assert!(!Format::Cpu.starts_entry::<X86_64>(256 << 39, 1));
        assert!(!Format::Cpu.starts_entry::<X86_64>(u64::MAX << 47, 1));
        let page = Phys::new(0x7000).unwrap();
        assert_eq!(X86_64::table_entry(page), 0x7007);
        // A page: user, present, not executable unless asked; a large
        // one says so; a device's is uncached.
        let nx = 1u64 << 63;
        assert_eq!(
            X86_64::leaf_entry(0x7000, 4, false, false, false),
            nx | 0x7005
        );
        assert_eq!(
            X86_64::leaf_entry(0x7000, 4, true, false, false),
            nx | 0x7007
        );
        assert_eq!(X86_64::leaf_entry(0x7000, 4, false, true, false), 0x7005);
        assert_eq!(
            X86_64::leaf_entry(0x20_0000, 3, true, false, false),
            nx | 0x20_0087
        );
        assert_eq!(
            X86_64::leaf_entry(0x7000, 4, true, false, true),
            nx | 0x701f
        );
    }

    /// The hardware layer forgets a translation by its address alone
    /// and for the loaded address space only. That is right only while
    /// nothing of a user's is global: a global entry outlives a load of
    /// the root register (review of the hardware layer, part 2).
    #[test]
    fn no_entry_this_code_can_make_is_global() {
        const GLOBAL: u64 = 1 << 8;
        let page = Phys::new(0x7000).unwrap();
        assert_eq!(X86_64::table_entry(page) & GLOBAL, 0);
        for level in 0..=8u8 {
            assert_eq!(
                Format::Cpu.table_entry::<X86_64>(page, level).unwrap_or(0) & GLOBAL,
                0
            );
            for bits in 0..8u8 {
                let (write, exec, uncached) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
                for at in [0x7000, 0x20_0000, 0x4000_0000, 0x000f_ffff_ffff_f000] {
                    let e = X86_64::leaf_entry(at, level, write, exec, uncached);
                    assert_eq!(e & GLOBAL, 0, "{at:#x} at level {level}");
                }
            }
        }
    }

    /// A processor faults on an entry with a bit where its level has
    /// none; the translator in the cloud does not look. Every entry
    /// this code can make for a processor, at the levels a frame can
    /// be mapped at (a page of 4 KiB, a page of 2 MiB) and for every
    /// table: nothing between the address and the no-execute bit, the
    /// page-size bit only in the page of 2 MiB, and in that page no
    /// bit below its size, where bit 12 would be a memory type.
    #[test]
    fn no_entry_for_a_processor_has_a_bit_its_level_has_not() {
        const BETWEEN: u64 = 0x7ff0_0000_0000_0000;
        const FLAGS: u64 = PRESENT | WRITABLE | USER | UNCACHED | LARGE | NO_EXECUTE;
        for at in [0x7000u64, 0x20_0000, 0x4000_0000, 0x000f_ffff_ffe0_0000] {
            let page = Phys::new(at).unwrap();
            for level in 2..=MAX_TABLE_LEVELS {
                let e = Format::Cpu.table_entry::<X86_64>(page, level).unwrap();
                assert_eq!(e, at | PRESENT | WRITABLE | USER);
                assert_eq!(e & (BETWEEN | LARGE | NO_EXECUTE), 0);
            }
            for bits in 0..8u8 {
                let (write, exec, uncached) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
                let small = X86_64::leaf_entry(at, MAX_TABLE_LEVELS, write, exec, uncached);
                assert_eq!(small & !FLAGS, at);
                assert_eq!(small & (BETWEEN | LARGE), 0);
                if at.is_multiple_of(1 << 21) {
                    let large = X86_64::leaf_entry(at, LARGE_LEVEL, write, exec, uncached);
                    assert_eq!(large & !FLAGS, at);
                    assert_eq!(large & BETWEEN, 0);
                    assert_eq!(large & LARGE, LARGE);
                    assert_eq!(large & 0x1f_f000, 0);
                }
            }
        }
    }

    #[test]
    fn a_devices_table_has_the_iommus_bits_and_its_whole_range() {
        let f = Format::Iommu;
        let (r, w) = (1u64 << 61, 1u64 << 62);
        let page = Phys::new(0x7000).unwrap();
        // A pointer says how many levels lie below it: three under the
        // top table's entry, one above the last level.
        assert_eq!(
            f.table_entry::<X86_64>(page, 2),
            Some(r | w | 0x7000 | 3 << 9 | 1)
        );
        assert_eq!(
            f.table_entry::<X86_64>(page, 3),
            Some(r | w | 0x7000 | 2 << 9 | 1)
        );
        assert_eq!(
            f.table_entry::<X86_64>(page, 4),
            Some(r | w | 0x7000 | 1 << 9 | 1)
        );
        assert_eq!(f.table_entry::<X86_64>(page, 1), None);
        assert_eq!(f.table_entry::<X86_64>(page, 5), None);
        assert_eq!(f.table_entry::<X86_64>(page, 0), None);
        // A page: present and readable, writable if asked, no levels
        // below, at the last level and one above alike; nothing of the
        // processor's format.
        assert_eq!(
            f.leaf_entry::<X86_64>(0x7000, 4, false, false, false),
            r | 0x7001
        );
        assert_eq!(
            f.leaf_entry::<X86_64>(0x7000, 4, true, false, false),
            r | w | 0x7001
        );
        assert_eq!(
            f.leaf_entry::<X86_64>(0x20_0000, 3, true, false, false),
            r | w | 0x20_0001
        );
        assert_eq!(Format::Cpu.table_entry::<X86_64>(page, 3), Some(0x7007));
        // All 48 bits are a device's.
        assert!(f.starts_entry::<X86_64>(511 << 39, 1));
        assert!(f.starts_entry::<X86_64>(256 << 39, 1));
        assert!(!f.starts_entry::<X86_64>(1 << 48, 1));
        assert!(!Format::Cpu.starts_entry::<X86_64>(256 << 39, 1));
        // The two ranges nothing is mapped in, to the byte, for a frame
        // that begins before one too. Address 0 is a device's.
        assert!(f.may_hold(0, 4096));
        assert!(!Format::Cpu.may_hold(0, 4096));
        assert!(Format::Cpu.may_hold(1 << 16, 4096));
        assert!(f.may_hold(0xfedf_f000, 4096));
        assert!(!f.may_hold(0xfee0_0000, 4096));
        assert!(!f.may_hold(0xfeef_f000, 4096));
        assert!(f.may_hold(0xfef0_0000, 4096));
        assert!(f.may_hold(0xfec0_0000, 1 << 21));
        assert!(!f.may_hold(0xfee0_0000, 1 << 21));
        assert!(f.may_hold(0xfc_ffff_f000, 4096));
        assert!(!f.may_hold(0xfd_0000_0000, 4096));
        assert!(!f.may_hold(0xff_ffe0_0000, 1 << 21));
        assert!(f.may_hold(0x100_0000_0000, 4096));
    }
}
