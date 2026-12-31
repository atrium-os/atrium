//! The step from EL2 to EL1, on each core that the firmware or PSCI
//! starts at EL2 (the note on arm64 §4, "Entry at EL2"). The values
//! are decided here; the architecture crate writes them and `ERET`s.
//!
//! EL2 is left with nothing a fault or a crafted call can use: no
//! stage 2, no traps of EL1's work, `HVC` undefined at EL1 (`HCD`),
//! and a vector table of the image's that stops on anything that
//! still arrives.

/// `HCR_EL2.RW`: EL1 is AArch64.
pub const HCR_RW: u64 = 1 << 31;
/// `HCR_EL2.E2H`: the host is at EL2 (VHE). Fixed at 1 on Apple's
/// cores, where it cannot be cleared.
pub const HCR_E2H: u64 = 1 << 34;
/// `HCR_EL2.HCD`: `HVC` is undefined at EL1, so nothing calls into
/// the EL2 the kernel leaves behind (review of 624a26ea). Only where
/// there is no EL3: with EL3 the bit is RES0 (`SCR_EL3.HCE` decides),
/// and an `HVC` from EL1 lands in the EL2 vectors the step left. So
/// those vectors, and the code they call, stay valid memory for as
/// long as the machine runs, on every core: they are in the image's
/// code, run with EL2's MMU off at their physical address, and the
/// kernel never gives those frames back (the kernel's thread,
/// 2026-12-31).
pub const HCR_HCD: u64 = 1 << 29;
/// `HCR_EL2.API` and `APK`: pointer authentication at EL1 and EL0 is
/// not trapped to EL2 (EL1's own `SCTLR_EL1` decides).
pub const HCR_API_APK: u64 = 1 << 41 | 1 << 40;

/// What the boot writes to `HCR_EL2`, given whether `E2H` reads as
/// fixed at 1 (written 0 and read back 1). `TGE`, `VM` (stage 2) and
/// every trap bit are 0 either way: EL1 runs as the machine's kernel,
/// as KVM runs a guest's on such a core.
#[must_use]
pub const fn hcr(e2h_fixed: bool) -> u64 {
    let e2h = if e2h_fixed { HCR_E2H } else { 0 };
    HCR_RW | HCR_HCD | HCR_API_APK | e2h
}

/// `CNTHCTL_EL2` without VHE: `EL1PCTEN` and `EL1PCEN`, the physical
/// counter and timer not trapped from EL1.
pub const CNTHCTL: u64 = 0b11;
/// `CNTHCTL_EL2` with `E2H = 1`, where the two bits sit at 10 and 11.
pub const CNTHCTL_E2H: u64 = 0b11 << 10;
/// `CNTVOFF_EL2`: the virtual counter is the physical one.
pub const CNTVOFF: u64 = 0;
/// `CPTR_EL2` without VHE: RES1 bits 13, 9 and 0 to 7, no trap of
/// vector registers (`TFP = 0`), trace trapped (`TTA`, bit 20). SVE and
/// SME are trapped to EL2 as well (`TZ`, bit 8, and `TSM`, bit 12, at
/// 1, which is also their RES1 where the processor lacks them): Columen
/// uses neither, and EL2's vectors stop the machine at one.
pub const CPTR: u64 = 0x33ff | 1 << 20;
/// `CPTR_EL2` with `E2H = 1`: the `CPACR`-like layout, `FPEN = 11`,
/// `ZEN` and `SMEN` open to EL1 (whose `CPACR_EL1` closes them), and
/// `TTA` (bit 28).
pub const CPTR_E2H: u64 = 0b11 << 20 | 0b11 << 16 | 0b11 << 24 | 1 << 28;
/// `ICC_SRE_EL2`: `SRE` (system registers) and `Enable` (EL1 may use
/// `ICC_SRE_EL1`).
pub const ICC_SRE: u64 = 1 << 0 | 1 << 3;
/// `MDCR_EL2`: no debug or performance-counter trap to EL2, and
/// `HPMN` at its reset of every counter EL1's. Bits 4:0 are filled
/// from `PMCR_EL0.N` by the architecture crate.
pub const MDCR_TRAPS: u64 = 0;
/// `VTTBR_EL2`: no stage-2 table.
pub const VTTBR: u64 = 0;
/// `SCTLR_EL1` as the step leaves it, for EL1 to start from: its RES1
/// bits (29, 28, 23, 22, 20, 11), the MMU, caches and alignment check
/// off, little-endian. The firmware leaves it UNKNOWN.
pub const SCTLR_EL1: u64 = 0x30d0_0800;
/// `SCTLR_EL2` as the step writes it first, before anything else at
/// EL2: its RES1 bits, the MMU and caches off, little-endian. A UEFI
/// loader may enter with EL2's MMU on (review of ee86b8b4c); with it
/// off, what the step and the vectors run is at its physical address.
pub const SCTLR_EL2: u64 = 0x30c5_0830;
/// `SPSR_EL2` for the `ERET`: EL1h with `D`, `A`, `I` and `F` masked.
pub const SPSR: u64 = 0b0101 | 0xf << 6;

/// How the firmware is called for PSCI.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Conduit {
    /// `HVC`: to a hypervisor beneath the kernel.
    Hvc,
    /// `SMC`: to the secure firmware.
    Smc,
}

/// Whether the conduit a description names can reach the firmware
/// from a kernel that started at `entered`. One that started at EL2
/// owns EL2 and has made `HVC` undefined, so only `SMC` reaches
/// anything; one that started at EL1 has a hypervisor or firmware
/// beneath it and either may be right.
#[must_use]
pub const fn conduit_reaches(entered: Level, conduit: Conduit) -> bool {
    match entered {
        Level::One => true,
        Level::Two => matches!(conduit, Conduit::Smc),
        Level::Other(_) => false,
    }
}

/// What `CurrentEL` says: the level in bits 3:2.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    /// EL1: nothing to do.
    One,
    /// EL2: this step first.
    Two,
    /// EL0 or EL3: no kernel starts there; the boot stops.
    Other(u64),
}

/// The level a core started at, from `CurrentEL`.
#[must_use]
pub const fn level(current_el: u64) -> Level {
    match current_el >> 2 & 0b11 {
        1 => Level::One,
        2 => Level::Two,
        n => Level::Other(n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el1_runs_as_the_kernel_with_or_without_vhe() {
        for fixed in [false, true] {
            let h = hcr(fixed);
            assert_ne!(h & HCR_RW, 0);
            // TGE (27) and VM (0) off; no trap of WFI/WFE (13, 14),
            // SMC (19), SVC... the trap bits are all clear.
            assert_eq!(h & (1 << 27 | 1), 0);
            assert_eq!(h & (1 << 13 | 1 << 14 | 1 << 19 | 1 << 26), 0);
            assert_eq!(h & HCR_E2H != 0, fixed);
        }
    }

    #[test]
    fn the_eret_lands_at_el1h_masked() {
        assert_eq!(SPSR & 0xf, 0b0101);
        assert_eq!(SPSR >> 6 & 0xf, 0xf);
        assert_eq!(level(SPSR & 0xc), Level::One);
    }

    #[test]
    fn hvc_is_undefined_below_an_el2_the_kernel_left() {
        assert_ne!(hcr(false) & HCR_HCD, 0);
        assert_ne!(hcr(true) & HCR_HCD, 0);
        assert!(!conduit_reaches(Level::Two, Conduit::Hvc));
        assert!(conduit_reaches(Level::Two, Conduit::Smc));
        assert!(conduit_reaches(Level::One, Conduit::Hvc));
        assert!(!conduit_reaches(Level::Other(3), Conduit::Smc));
    }

    #[test]
    fn el1_has_the_physical_counter_and_timer() {
        assert_eq!(CNTHCTL & 0b11, 0b11);
        assert_eq!(CNTHCTL_E2H >> 10 & 0b11, 0b11);
    }

    #[test]
    fn levels_are_read_from_bits_three_and_two() {
        assert_eq!(level(0x4), Level::One);
        assert_eq!(level(0x8), Level::Two);
        assert_eq!(level(0x0), Level::Other(0));
        assert_eq!(level(0xc), Level::Other(3));
    }
}
