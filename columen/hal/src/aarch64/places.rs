//! The places of a machine's devices as a description says them,
//! checked against the machine before any is believed (the note on
//! arm64 §6, A64-6).
//!
//! A forma is built into the image, and the machine it boots on may
//! not be the one it describes. So every range it names (the GIC's
//! distributor and redistributors, the GICv2m frame, the UART, the
//! timer's frames, the PCI windows) is held against the firmware's
//! memory map and the processor's physical address size. One that
//! overlaps memory, overlaps another, is empty, wraps, or lies beyond
//! what the processor can address stops the boot, by name. Without
//! this a stale file would make a device frame over RAM, and the cell
//! given it could reach any memory it liked. The same check holds for
//! ACPI's ranges when they come.

use crate::memory::Region;

/// A range of device registers a description names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Place {
    /// What it is, for the boot's line.
    pub name: &'static str,
    /// Where it begins.
    pub base: u64,
    /// How many bytes.
    pub bytes: u64,
}

impl Place {
    /// The first byte past it, if there is one.
    const fn end(&self) -> Option<u64> {
        self.base.checked_add(self.bytes)
    }
}

/// Why a description is not this machine's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mismatch {
    /// The range is empty or runs past the end of the address space.
    Malformed(&'static str),
    /// It is not on a 4 KiB page of its own: a page of registers is
    /// given whole or not at all.
    Unaligned(&'static str),
    /// It ends beyond what the processor can address (`PARange`).
    Beyond(&'static str),
    /// The firmware calls some of it memory.
    OverRam(&'static str),
    /// It overlaps another range of the description.
    Overlaps(&'static str, &'static str),
}

const PAGE: u64 = 4096;

/// Check every place against the map and against the others.
///
/// `pa_bits` is the processor's physical address size, from
/// `ID_AA64MMFR0_EL1.PARange`.
///
/// # Errors
/// The first mismatch found, in the order of `places`.
pub fn check(places: &[Place], map: &[Region], pa_bits: u32) -> Result<(), Mismatch> {
    let limit = 1u64.checked_shl(pa_bits).unwrap_or(u64::MAX);
    for (i, p) in places.iter().enumerate() {
        let end = match p.end() {
            Some(end) if p.bytes != 0 => end,
            _ => return Err(Mismatch::Malformed(p.name)),
        };
        if p.base % PAGE != 0 || p.bytes % PAGE != 0 {
            return Err(Mismatch::Unaligned(p.name));
        }
        if end > limit {
            return Err(Mismatch::Beyond(p.name));
        }
        let meets =
            |base: u64, bytes: u64| base < end && p.base < base.saturating_add(bytes) && bytes != 0;
        if map.iter().any(|r| r.ram() && meets(r.base, r.bytes)) {
            return Err(Mismatch::OverRam(p.name));
        }
        if let Some(other) = places
            .iter()
            .skip(i.saturating_add(1))
            .find(|q| meets(q.base, q.bytes))
        {
            return Err(Mismatch::Overlaps(p.name, other.name));
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::memory::CONVENTIONAL;

    /// Vaahana's arm64 board, as its layout has it.
    fn vaahana() -> [Place; 5] {
        [
            Place {
                name: "gic-distributor",
                base: 0x0800_0000,
                bytes: 0x1_0000,
            },
            Place {
                name: "gic-redistributors",
                base: 0x080a_0000,
                bytes: 0x2_0000,
            },
            Place {
                name: "uart",
                base: 0x0b00_0000,
                bytes: 0x1000,
            },
            Place {
                name: "gicv2m",
                base: 0x0b01_0000,
                bytes: 0x1000,
            },
            Place {
                name: "pci-ecam",
                base: 0x3000_0000,
                bytes: 0x100_0000,
            },
        ]
    }

    fn ram(base: u64, bytes: u64) -> Region {
        Region {
            base,
            bytes,
            kind: CONVENTIONAL,
            attributes: 0,
        }
    }

    #[test]
    fn the_board_as_it_is_passes() {
        let map = [ram(0x4000_0000, 1 << 30)];
        assert_eq!(check(&vaahana(), &map, 40), Ok(()));
    }

    #[test]
    fn a_range_over_memory_stops_the_boot() {
        let map = [ram(0x0b00_0000, 0x1000)];
        assert_eq!(check(&vaahana(), &map, 40), Err(Mismatch::OverRam("uart")));
        // Reserved memory is not RAM: a device may sit in it.
        let reserved = [Region {
            kind: crate::memory::RESERVED,
            ..map[0]
        }];
        assert_eq!(check(&vaahana(), &reserved, 40), Ok(()));
    }

    #[test]
    fn two_ranges_that_meet_stop_the_boot() {
        let mut p = vaahana();
        p[3].base = 0x0b00_0000;
        assert_eq!(
            check(&p, &[], 40),
            Err(Mismatch::Overlaps("uart", "gicv2m"))
        );
    }

    #[test]
    fn a_range_beyond_the_processor_stops_the_boot() {
        let mut p = vaahana();
        p[4].base = 1 << 40;
        assert_eq!(check(&p, &[], 40), Err(Mismatch::Beyond("pci-ecam")));
        assert_eq!(check(&p, &[], 48), Ok(()));
    }

    #[test]
    fn empty_wrapping_and_unaligned_ranges_stop_the_boot() {
        let mut p = vaahana();
        p[2].bytes = 0;
        assert_eq!(check(&p, &[], 40), Err(Mismatch::Malformed("uart")));
        p[2] = Place {
            name: "uart",
            base: u64::MAX - 0xfff,
            bytes: 0x2000,
        };
        assert_eq!(check(&p, &[], 64), Err(Mismatch::Malformed("uart")));
        p[2] = Place {
            name: "uart",
            base: 0x0b00_0800,
            bytes: 0x1000,
        };
        assert_eq!(check(&p, &[], 40), Err(Mismatch::Unaligned("uart")));
    }
}
