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

/// `MAIR_EL1`: attribute 0 device-nGnRE, attribute 1 normal memory,
/// write-back, read and write allocate, inner and outer.
pub const MAIR: u64 = 0x04 | 0xff << 8;
/// Attribute index of device memory.
pub const DEVICE: u64 = 0;
/// Attribute index of normal memory.
pub const NORMAL: u64 = 1;

/// `TCR_EL1`: `T0SZ`, `T1SZ`, 4 KiB granules in both halves, inner
/// shareable write-back walks, `EPD1 = 1` (no upper half yet: the boot
/// runs identity-mapped), `IPS` from `ID_AA64MMFR0_EL1.PARange`,
/// `TBI0 = 0` (review rule A64-4), `AS = 0` (8-bit ASIDs, which every
/// processor has).
#[must_use]
pub const fn tcr(pa_range: u64) -> u64 {
    let walks = 0b11 << 12 | 0b01 << 10 | 0b01 << 8; // SH0, ORGN0, IRGN0
    let upper = 0b10 << 30 | 1 << 23 | TSZ << 16; // TG1 = 4 KiB, EPD1, T1SZ
    let ips = if pa_range > 0b110 { 0b110 } else { pa_range };
    TSZ | walks | upper | ips << 32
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let t = tcr(2);
        assert_eq!(t & 0x3f, 16);
        assert_eq!((t >> 16) & 0x3f, 16);
        assert_eq!(t & 1 << 37, 0, "TBI0");
        assert_eq!((t >> 32) & 0b111, 2);
        assert_eq!((t >> 14) & 0b11, 0, "TG0 = 4 KiB");
        assert_ne!(t & 1 << 23, 0, "EPD1");
        assert_eq!((tcr(0xf) >> 32) & 0b111, 0b110);
    }
}
