//! What EL0 may do, written at boot on every core and never left at
//! its reset value (the note on arm64 §6, A64-1(b) and (c)).
//!
//! Reset values of these registers are architecturally unknown on a
//! warm reset, and firmware leaves what it likes. So the boot writes
//! each, reads each back, and [`wrong`] names the first that differs:
//! the boot then stops loudly. The table:
//!
//! | register | EL0 may | EL0 may not |
//! |---|---|---|
//! | `SCTLR_EL1` | `DC ZVA` (`DZE`), read `CTR_EL0` (`UCT`) | touch `DAIF` (`UMA`), cache maintenance (`UCI`), `WFI` and `WFE` without a trap (`nTWI`, `nTWE`), pointer authentication (`EnIA`, `EnIB`, `EnDA`, `EnDB`: off until its keys are the thread's), `SCXTNUM_EL0` (`TSCXT`) |
//! | `CNTKCTL_EL1` | read the virtual counter | the physical counter, either timer, the event stream |
//! | `PMUSERENR_EL0` | nothing | any performance counter |
//! | `MDSCR_EL1` | nothing | debug events into the kernel (`KDE`, `MDE`), single step (`SS`), the debug channel (`TDCC`) |
//! | `CPACR_EL1` | NEON | SVE (`ZEN`), SME (`SMEN`), trace (`TTA`); EL0 has NEON once the kernel saves it (`FPEN = 11`); the kernel is built without it |
//!
//! `SCTLR_EL1` holds more than what EL0 may: [`sctlr`] decides all of
//! it, the MMU's bits as the boot asks.

/// One bit of `SCTLR_EL1`.
const fn bit(n: u32) -> u64 {
    1 << n
}

/// `SCTLR_EL1.SA0`: EL0's stack pointer is checked for alignment.
pub const SA0: u64 = bit(4);
/// `UMA`: EL0 may touch `DAIF`. Off.
pub const UMA: u64 = bit(9);
/// `EnDB`.
pub const EN_DB: u64 = bit(13);
/// `DZE`: EL0 may `DC ZVA`. On: it zeroes only what EL0 may write.
pub const DZE: u64 = bit(14);
/// `UCT`: EL0 may read `CTR_EL0`. On: it tells nothing of others.
pub const UCT: u64 = bit(15);
/// `nTWI`: `WFI` at EL0 does not trap. Off: it traps.
pub const N_TWI: u64 = bit(16);
/// `nTWE`: likewise `WFE`. Off.
pub const N_TWE: u64 = bit(18);
/// `WXN`: a page that can be written cannot be run.
pub const WXN: u64 = bit(19);
/// `TSCXT`: EL0's use of `SCXTNUM_EL0` traps.
pub const TSCXT: u64 = bit(20);
/// `SPAN`: off, so that `PAN` is set on every entry to EL1.
pub const SPAN: u64 = bit(23);
/// `E0E`: EL0 little-endian (off).
pub const E0E: u64 = bit(24);
/// `UCI`: EL0 may maintain caches. Off.
pub const UCI: u64 = bit(26);
/// `EnDA`.
pub const EN_DA: u64 = bit(27);
/// `EnIB`.
pub const EN_IB: u64 = bit(30);
/// `EnIA`.
pub const EN_IA: u64 = bit(31);

/// `SCTLR_EL1.M`, `C` and `I`: the MMU and the caches, on once the
/// boot's first tables are loaded.
pub const MMU: u64 = bit(0) | bit(2) | bit(12);
/// `SA`: the kernel's stack pointer is checked for alignment.
pub const SA: u64 = bit(3);
/// `ITD` and `SED`: RES1 where EL0 has no AArch32, as on every core
/// Columen runs on.
pub const ITD_SED: u64 = bit(7) | bit(8);
/// `EOS` and `EIS`: exception return and entry are context
/// synchronising (RES1 before they had names).
pub const EOS_EIS: u64 = bit(11) | bit(22);
/// `nTLSMD` and `LSMAOE`: RES1 where EL0 has no AArch32.
pub const LSM: u64 = bit(28) | bit(29);

/// The whole of `SCTLR_EL1`, decided here and compared whole after it is
/// written (review of the kernel's thread, 2026-12-31): nothing is
/// taken from what the firmware left. On: the bits above, `DZE`, `UCT`,
/// `WXN`, `TSCXT`, `SA0`, and the MMU and caches if `mmu`. Off,
/// among the rest: `A` (no alignment faults), `UMA`, `UCI`, `nTWI`,
/// `nTWE`, `SPAN` (so `PAN` is set on every entry), `EE` and `E0E`
/// (little-endian), pointer authentication (`EnIA`, `EnIB`, `EnDA`,
/// `EnDB`: off until its keys are the thread's), and every bit above
/// 31 (no `BT0` or `BT1` until code pages carry `GP`, no tags
/// (`ATA`, `ATA0`, `TCF`, `TCF0`), no `EnTP2`, `EPAN`, `MSCEn`).
#[must_use]
pub const fn sctlr(mmu: bool) -> Sctlr {
    let on = if mmu { MMU } else { 0 };
    Sctlr(LSM | EOS_EIS | ITD_SED | SA | SA0 | DZE | UCT | WXN | TSCXT | on)
}

/// `SCTLR_EL1` as the entry writes it to turn the MMU on: [`sctlr`]'s
/// with the MMU, but `WXN`, as the entry's one 2 MiB block of the image
/// is both written and run until the kernel's own tables are loaded;
/// then the kernel writes `sctlr(true)`.
pub const BOOT: u64 = sctlr(true).0 & !WXN;

/// A value of `SCTLR_EL1` made by [`sctlr`], the only one the
/// architecture crate writes there: a plain write of any value could take
/// away what the kernel stands on (`WXN`, the MMU; the kernel's thread,
/// 2026-12-31).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sctlr(u64);

impl Sctlr {
    /// The register's value.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }
    /// Whether it has the MMU and caches on.
    #[must_use]
    pub const fn mmu(self) -> bool {
        self.0 & MMU == MMU
    }
}

/// `CNTKCTL_EL1`: `EL0VCTEN` alone. `EL0PCTEN`, `EVNTEN`, `EL0VTEN`
/// and `EL0PTEN` off, no event stream.
pub const CNTKCTL: u64 = 1 << 1;
/// `PMUSERENR_EL0`: nothing.
pub const PMUSERENR: u64 = 0;

/// Whether the processor has the performance monitors
/// (`ID_AA64DFR0_EL1.PMUVer`, bits 11:8, neither 0 nor the
/// implementation's own 0xf). Without them `PMUSERENR_EL0` and
/// `PMCR_EL0` are undefined instructions (Vaahana's HVF guest has none),
/// and EL0 has no monitors to reach.
#[must_use]
pub const fn has_pmu(dfr0: u64) -> bool {
    let version = (dfr0 >> 8) & 0xf;
    version != 0 && version != 0xf
}
/// `MDSCR_EL1`: `TDCC` on (EL0's debug channel traps); `SS`, `KDE`
/// and `MDE` off.
pub const MDSCR: u64 = 1 << 12;
/// Whether the kernel saves and loads a thread's vector registers on
/// every switch (vectors §8). Until it does, no thread may have them:
/// one thread's would be the next one's on that core, a leak between
/// cells (review A64-14).
pub const SAVES_VECTORS: bool = true;

/// `CPACR_EL1` at rest: `FPEN = 11` once the kernel saves a thread's
/// vector registers ([`SAVES_VECTORS`]), so that EL0 has NEON, and
/// `FPEN = 00` until then, so that NEON at EL0 is a fault the thread's
/// handler hears of; `ZEN = 00`, `SMEN = 00`, `TTA = 1`. `FPEN = 01`
/// would trap EL0 and leave EL1 alone, the other way round from what
/// it was once taken for here: no value traps EL1 alone. EL1 having
/// them changes nothing, since the kernel is built without them and
/// every word of its image is read to show it
/// (`scripts/columen-vectors-aarch64.py`), but for the two functions
/// that save and load a thread's.
pub const CPACR: u64 = if SAVES_VECTORS { 0b11 << 20 } else { 0 } | 1 << 28;
// No thread has the vector registers unless the kernel keeps them.
const _: () = assert!(SAVES_VECTORS || CPACR >> 20 & 0b11 == 0);
/// `CPACR_EL1.TTA`, which is RES0 where the processor has no trace
/// unit reached by system registers (`ID_AA64DFR0_EL1.TraceVer`, bits
/// 7:4, is 0; so on Vaahana's HVF guest): there it reads back 0, and
/// there is nothing for EL0 to reach.
pub const CPACR_TTA: u64 = 1 << 28;

/// Whether the processor has a trace unit reached by system registers.
#[must_use]
pub const fn has_trace(dfr0: u64) -> bool {
    (dfr0 >> 4) & 0xf != 0
}

/// Whether the processor has a random number generator, `RNDR` and
/// `RNDRRS` (`ID_AA64ISAR0_EL1.RNDR`, bits 63:60, not 0). Without it
/// they are undefined instructions, and the key is made of the
/// firmware's bytes alone (`columen_kernel::rest::Seeds::enough`).
#[must_use]
pub const fn has_random(isar0: u64) -> bool {
    isar0 >> 60 != 0
}

/// `CPACR_EL1` while the kernel saves or loads a thread's vector
/// registers: as at rest, once it does ([`CPACR`]).
pub const CPACR_SAVING: u64 = 0b11 << 20 | 1 << 28;
const _: () = assert!(!SAVES_VECTORS || CPACR == CPACR_SAVING);
/// `CPACR_EL1` while the kernel runs in a checking build
/// (`vector-guard`): `FPEN = 00`, so that a vector instruction at EL1
/// faults, as `CR0.TS` makes one on x86-64; set again at each entry
/// from EL0 and by the save and load, and [`CPACR`] again on the way
/// back to EL0.
pub const CPACR_GUARDED: u64 = 1 << 28;
const _: () = assert!(CPACR_GUARDED >> 20 & 0b11 == 0 && CPACR_GUARDED & !CPACR == 0);

/// The registers as read back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Control {
    /// `SCTLR_EL1`.
    pub sctlr: u64,
    /// `CNTKCTL_EL1`.
    pub cntkctl: u64,
    /// `PMUSERENR_EL0`, where the processor has the performance
    /// monitors ([`has_pmu`]).
    pub pmuserenr: Option<u64>,
    /// `MDSCR_EL1`.
    pub mdscr: u64,
    /// `CPACR_EL1`.
    pub cpacr: u64,
}

/// A register that does not hold what the boot wrote.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wrong {
    /// `SCTLR_EL1`, with what it reads.
    Sctlr(u64),
    /// `CNTKCTL_EL1`.
    Cntkctl(u64),
    /// `PMUSERENR_EL0`.
    Pmuserenr(u64),
    /// `MDSCR_EL1`.
    Mdscr(u64),
    /// `CPACR_EL1`.
    Cpacr(u64),
}

/// The first of the registers read back that is not as written, or
/// none. `PMUSERENR_EL0` and `MDSCR_EL1` are compared whole, since
/// every bit of them is EL0's or the debugger's; `CNTKCTL_EL1` and
/// `CPACR_EL1` whole too, since a bit this layer does not know is one
/// it did not mean to set, but for `TTA` where there is no trace unit
/// ([`has_trace`]): RES0 there, it may read back 0 (Vaahana's HVF
/// guest) or as written (QEMU's `virt` under TCG).
#[must_use]
pub const fn wrong(read: &Control, trace: bool, mmu: bool) -> Option<Wrong> {
    let tta = if trace { 0 } else { CPACR_TTA };
    if read.sctlr != sctlr(mmu).value() {
        return Some(Wrong::Sctlr(read.sctlr));
    }
    if read.cntkctl != CNTKCTL {
        return Some(Wrong::Cntkctl(read.cntkctl));
    }
    if let Some(pmuserenr) = read.pmuserenr {
        if pmuserenr != PMUSERENR {
            return Some(Wrong::Pmuserenr(pmuserenr));
        }
    }
    if read.mdscr != MDSCR {
        return Some(Wrong::Mdscr(read.mdscr));
    }
    if read.cpacr & !tta != CPACR & !tta {
        return Some(Wrong::Cpacr(read.cpacr));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written() -> Control {
        Control {
            sctlr: sctlr(false).value(),
            cntkctl: CNTKCTL,
            pmuserenr: Some(PMUSERENR),
            mdscr: MDSCR,
            cpacr: CPACR,
        }
    }

    #[test]
    fn what_is_written_reads_back_as_right() {
        assert_eq!(wrong(&written(), true, false), None);
        let on = Control {
            sctlr: sctlr(true).value(),
            ..written()
        };
        assert_eq!(wrong(&on, true, true), None);
        // Each compared whole: the MMU's bits are the boot's to ask for.
        assert!(wrong(&on, true, false).is_some());
        // What the kernel's Mac run read back with the MMU off.
        assert_eq!(sctlr(false).value(), 0x3058_c998);
    }

    #[test]
    fn el0_cannot_mask_interrupts_or_maintain_caches() {
        for s in [sctlr(false).value(), sctlr(true).value()] {
            assert_eq!(s & (UMA | UCI | N_TWI | N_TWE | SPAN | E0E), 0);
            assert_eq!(s & (EN_IA | EN_IB | EN_DA | EN_DB), 0);
            assert_eq!(s >> 32, 0, "nothing above bit 31");
            assert_eq!(s & bit(1), 0, "no alignment faults");
            assert_eq!(s & bit(25), 0, "little-endian");
        }
    }

    #[test]
    fn each_register_left_as_reset_is_found() {
        let good = written();
        let cases = [
            Control {
                sctlr: good.sctlr | UMA,
                ..good
            },
            Control {
                sctlr: good.sctlr | 1 << 43,
                ..good
            },
            Control {
                sctlr: good.sctlr | UCI,
                ..good
            },
            Control {
                cntkctl: 0b11,
                ..good
            },
            Control {
                cntkctl: CNTKCTL | 1 << 8,
                ..good
            },
            Control {
                pmuserenr: Some(1),
                ..good
            },
            Control {
                mdscr: MDSCR | 1 << 13,
                ..good
            },
            Control {
                cpacr: CPACR | 0b11 << 24,
                ..good
            },
        ];
        for c in cases {
            assert!(wrong(&c, true, false).is_some(), "{c:x?}");
        }
    }

    #[test]
    fn the_kernel_has_no_neon_at_rest_and_nobody_has_sve_or_sme() {
        assert_eq!(CPACR >> 20 & 0b11, if SAVES_VECTORS { 0b11 } else { 0 });
        assert_eq!(CPACR >> 16 & 0b11, 0);
        assert_eq!(CPACR >> 24 & 0b11, 0);
        assert_eq!(CPACR_SAVING >> 16 & 0b11, 0);
        assert_eq!(CPACR_SAVING >> 24 & 0b11, 0);
    }

    #[test]
    fn performance_monitors_are_read_from_bits_11_to_8() {
        // What Vaahana's HVF guest reports: none.
        assert!(!has_pmu(0x1030_5006));
        assert!(has_pmu(0x0000_0100));
        assert!(!has_pmu(0x0000_0f00));
    }

    #[test]
    fn no_monitors_is_nothing_to_check() {
        let mut read = written();
        read.pmuserenr = None;
        assert_eq!(wrong(&read, true, false), None);
    }

    #[test]
    fn tta_alone_may_read_back_either_way_without_a_trace_unit() {
        // What Vaahana's HVF guest reports: no trace unit.
        assert!(!has_trace(0x1030_5006));
        assert!(has_trace(0x10));
        assert!(has_random(1 << 60));
        assert!(!has_random(!(0xf << 60)));
        let mut read = written();
        read.cpacr = CPACR & !CPACR_TTA;
        assert_eq!(wrong(&read, false, false), None);
        assert_eq!(
            wrong(&read, true, false),
            Some(Wrong::Cpacr(CPACR & !CPACR_TTA))
        );
        // Or as written.
        read.cpacr = CPACR;
        assert_eq!(wrong(&read, false, false), None);
        // Without one, every other bit still counts.
        read.cpacr = (CPACR | 0b01 << 16) & !CPACR_TTA;
        assert!(wrong(&read, false, false).is_some());
        read.cpacr = CPACR | 0b01 << 16;
        assert!(wrong(&read, false, false).is_some());
        // With a trace unit (`TraceVer` not 0), `TTA` read back clear
        // is wrong, as is any other bit, and only `CPACR` passes.
        let traced = has_trace(0x1030_5016);
        assert!(traced);
        read.cpacr = CPACR & !CPACR_TTA;
        assert_eq!(wrong(&read, traced, false), Some(Wrong::Cpacr(read.cpacr)));
        read.cpacr = CPACR | 0b01 << 16;
        assert!(wrong(&read, traced, false).is_some());
        read.cpacr = CPACR;
        assert_eq!(wrong(&read, traced, false), None);
    }
}
