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
//! | `CPACR_EL1` | NEON | SVE (`ZEN`), SME (`SMEN`), trace (`TTA`); the kernel itself has no NEON (`FPEN = 01`) |
//!
//! `SCTLR_EL1` holds more than what EL0 may: only [`SCTLR_DECIDED`]
//! is written from here, the rest is the boot's.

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

/// Every bit of `SCTLR_EL1` decided here.
pub const SCTLR_DECIDED: u64 = SA0
    | UMA
    | EN_DB
    | DZE
    | UCT
    | N_TWI
    | N_TWE
    | WXN
    | TSCXT
    | SPAN
    | E0E
    | UCI
    | EN_DA
    | EN_IB
    | EN_IA;
/// Of those, the ones that are on.
pub const SCTLR_ON: u64 = SA0 | DZE | UCT | WXN | TSCXT;

/// `SCTLR_EL1` with this layer's bits as decided and every other bit
/// as `current` has it.
#[must_use]
pub const fn sctlr(current: u64) -> u64 {
    current & !SCTLR_DECIDED | SCTLR_ON
}

/// `CNTKCTL_EL1`: `EL0VCTEN` alone. `EL0PCTEN`, `EVNTEN`, `EL0VTEN`
/// and `EL0PTEN` off, no event stream.
pub const CNTKCTL: u64 = 1 << 1;
/// `PMUSERENR_EL0`: nothing.
pub const PMUSERENR: u64 = 0;
/// `MDSCR_EL1`: `TDCC` on (EL0's debug channel traps); `SS`, `KDE`
/// and `MDE` off.
pub const MDSCR: u64 = 1 << 12;
/// `CPACR_EL1` at rest: `FPEN = 01` (EL0 uses NEON, EL1 traps on it:
/// the kernel is built without it), `ZEN = 00`, `SMEN = 00`,
/// `TTA = 1`. The save and load of a thread's vector registers open
/// `FPEN` to `11` around themselves and close it again, with an `ISB`
/// each way.
pub const CPACR: u64 = 0b01 << 20 | 1 << 28;
/// `CPACR_EL1` while the kernel saves or loads a thread's vector
/// registers.
pub const CPACR_SAVING: u64 = 0b11 << 20 | 1 << 28;

/// The registers as read back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Control {
    /// `SCTLR_EL1`.
    pub sctlr: u64,
    /// `CNTKCTL_EL1`.
    pub cntkctl: u64,
    /// `PMUSERENR_EL0`.
    pub pmuserenr: u64,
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
/// it did not mean to set.
#[must_use]
pub const fn wrong(read: &Control) -> Option<Wrong> {
    if read.sctlr & SCTLR_DECIDED != SCTLR_ON {
        return Some(Wrong::Sctlr(read.sctlr));
    }
    if read.cntkctl != CNTKCTL {
        return Some(Wrong::Cntkctl(read.cntkctl));
    }
    if read.pmuserenr != PMUSERENR {
        return Some(Wrong::Pmuserenr(read.pmuserenr));
    }
    if read.mdscr != MDSCR {
        return Some(Wrong::Mdscr(read.mdscr));
    }
    if read.cpacr != CPACR {
        return Some(Wrong::Cpacr(read.cpacr));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(sctlr_before: u64) -> Control {
        Control {
            sctlr: sctlr(sctlr_before),
            cntkctl: CNTKCTL,
            pmuserenr: PMUSERENR,
            mdscr: MDSCR,
            cpacr: CPACR,
        }
    }

    #[test]
    fn what_is_written_reads_back_as_right_from_any_start() {
        // The probe's SCTLR on the Mac, all ones, and all zeroes.
        for before in [0x30d0_1985, u64::MAX, 0] {
            assert_eq!(wrong(&written(before)), None, "{before:#x}");
        }
    }

    #[test]
    fn el0_cannot_mask_interrupts_or_maintain_caches() {
        let s = sctlr(u64::MAX);
        assert_eq!(s & (UMA | UCI | N_TWI | N_TWE | SPAN | E0E), 0);
        assert_eq!(s & (EN_IA | EN_IB | EN_DA | EN_DB), 0);
        // Bits this layer does not decide are the boot's.
        assert_eq!(s & !SCTLR_DECIDED, !SCTLR_DECIDED);
    }

    #[test]
    fn each_register_left_as_reset_is_found() {
        let good = written(0);
        let cases = [
            Control {
                sctlr: good.sctlr | UMA,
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
                pmuserenr: 1,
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
            Control {
                cpacr: CPACR_SAVING,
                ..good
            },
        ];
        for c in cases {
            assert!(wrong(&c).is_some(), "{c:x?}");
        }
    }

    #[test]
    fn the_kernel_has_no_neon_at_rest_and_nobody_has_sve_or_sme() {
        assert_eq!(CPACR >> 20 & 0b11, 0b01);
        assert_eq!(CPACR >> 16 & 0b11, 0);
        assert_eq!(CPACR >> 24 & 0b11, 0);
        assert_eq!(CPACR_SAVING >> 16 & 0b11, 0);
        assert_eq!(CPACR_SAVING >> 24 & 0b11, 0);
    }
}
