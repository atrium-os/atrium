//! GICv3, decided here and written by the architecture crate (the note
//! on arm64 §3): the distributor's, a core's redistributor's and the
//! CPU interface's registers, and how an interrupt's number is read.
//! Everything an interrupt can do is Group 1 non-secure, as seen from
//! EL1 with affinity routing (`ARE_NS`); no interrupt is enabled before
//! the kernel gives it to someone, but the timer's.
//!
//! Register layouts: Arm GIC architecture specification (IHI 0069),
//! chapters 12 (the distributor, `GICD_*`), 12.10 on (the redistributor,
//! `GICR_*`) and 12.11 (the CPU interface's system registers, `ICC_*`).

/// The board's distributor and redistributors (Vaahana's arm64 board,
/// by its constants until the forma).
pub const VAAHANA_DISTRIBUTOR: u64 = 0x0800_0000;
/// The first redistributor.
pub const VAAHANA_REDISTRIBUTORS: u64 = 0x080a_0000;
/// The end of the redistributors' region.
pub const VAAHANA_REDISTRIBUTORS_END: u64 = 0x0b00_0000;
/// The distributor's bytes.
pub const DISTRIBUTOR_BYTES: u64 = 0x1_0000;
/// One redistributor of GICv3: its control frame and its SGI frame.
pub const REDISTRIBUTOR_BYTES: u64 = 0x2_0000;
/// GICv4's adds two frames for virtual interrupts.
pub const REDISTRIBUTOR_BYTES_V4: u64 = 0x4_0000;

/// Interrupt numbers: software 0 to 15, per core 16 to 31, shared 32
/// to 1019, special 1020 to 1023.
pub const FIRST_PER_CORE: u32 = 16;
/// The first shared one.
pub const FIRST_SHARED: u32 = 32;
/// The end of the shared ones.
pub const SHARED_END: u32 = 1020;
/// The number `ICC_IAR1_EL1` reads when there is nothing to take.
pub const SPURIOUS: u32 = 1023;
/// The virtual timer's (EL1) interrupt, a per-core one by the
/// architecture's recommendation and every board's device tree.
pub const VIRTUAL_TIMER: u32 = 27;

/// The priority of every interrupt the kernel enables: one level for
/// all, so none preempts another inside the kernel.
pub const PRIORITY: u8 = 0xa0;
/// `ICC_PMR_EL1`: everything above the lowest level is taken.
pub const PMR: u64 = 0xf0;
/// `ICC_SRE_EL1`: system registers (`SRE`), with `DFB` and `DIB`, which
/// are fixed at 1 where EL2 or EL3 says so.
pub const SRE: u64 = 0b111;
/// `ICC_CTLR_EL1`: `EOImode = 1`, the drop of priority and the
/// deactivation apart (`lines::CTLR_EOI_APART`), so that a line that
/// arrived can be left active until `Ack` (lines design §3). Everything
/// else is deactivated at its end ([`WHOLE`]).
pub const CTLR: u64 = super::lines::CTLR_EOI_APART;
/// The end of an interrupt that is no line held: its priority dropped,
/// then deactivated.
pub const WHOLE: [Option<super::lines::End>; 2] = [
    Some(super::lines::End::Drop),
    Some(super::lines::End::Deactivate),
];
/// `ICC_BPR1_EL1`: no preemption groups below the one level.
pub const BPR1: u64 = 0;
/// `ICC_IGRPEN1_EL1`: Group 1 on.
pub const IGRPEN1: u64 = 1;

/// `GICD_CTLR` as seen from the non-secure side: `ARE_NS` (bit 4) and
/// `EnableGrp1A` (bit 1); `RWP` (bit 31) is read until 0 after a write.
pub const GICD_CTLR: u64 = 0x0000;
/// Its value.
pub const DISTRIBUTOR_ON: u32 = 1 << 4 | 1 << 1;
/// `GICD_CTLR.RWP`: a write is still taking effect.
pub const RWP: u32 = 1 << 31;
/// `GICD_TYPER`.
pub const GICD_TYPER: u64 = 0x0004;
/// `GICR_CTLR` and `GICR_WAKER`, `GICR_TYPER`, in the control frame.
pub const GICR_CTLR: u64 = 0x0000;
/// `GICR_TYPER`, 64 bits.
pub const GICR_TYPER: u64 = 0x0008;
/// `GICR_WAKER`.
pub const GICR_WAKER: u64 = 0x0014;
/// `GICR_WAKER.ProcessorSleep`.
pub const PROCESSOR_SLEEP: u32 = 1 << 1;
/// `GICR_WAKER.ChildrenAsleep`.
pub const CHILDREN_ASLEEP: u32 = 1 << 2;
/// The SGI frame, after the control frame.
pub const SGI_FRAME: u64 = 0x1_0000;

/// The shared interrupts a distributor has, by `GICD_TYPER.ITLinesNumber`:
/// 32 times one more than it, less the 32 that are not shared, and at
/// most up to 1020.
#[must_use]
pub const fn shared_lines(typer: u32) -> u32 {
    let lines = ((typer & 0x1f).saturating_add(1)).saturating_mul(32);
    let lines = if lines > SHARED_END {
        SHARED_END
    } else {
        lines
    };
    lines.saturating_sub(FIRST_SHARED)
}

/// The offset of the `n`th 32-bit word of the registers at `base`.
fn word(base: u64, n: u32) -> u64 {
    base.saturating_add(u64::from(n).saturating_mul(4))
}

/// A register write the architecture crate makes: a 32-bit register at
/// `offset` from a frame's base, then `value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Write {
    /// From the frame's base.
    pub offset: u64,
    /// The word.
    pub value: u32,
}

/// The distributor's writes for its shared interrupts `from..to` (a
/// multiple of 32 apart, from [`FIRST_SHARED`]): each disabled, its
/// pending and active states cleared, in Group 1 non-secure, at [`PRIORITY`],
/// level-triggered. Routing comes when one is given to a cell.
pub fn distributor(from: u32, to: u32) -> impl Iterator<Item = Write> {
    let words = from.div_euclid(32)..to.div_ceil(32);
    let groups = words.clone().map(|n| Write {
        offset: word(0x0080, n),
        value: u32::MAX,
    });
    let off = words.clone().map(|n| Write {
        offset: word(0x0180, n),
        value: u32::MAX,
    });
    let unpend = words.clone().map(|n| Write {
        offset: word(0x0280, n),
        value: u32::MAX,
    });
    // Not active either: a line the firmware left active never comes
    // again (review of 771fd82c9).
    let inactive = words.map(|n| Write {
        offset: word(0x0380, n),
        value: u32::MAX,
    });
    let priorities = (from.div_euclid(4)..to.div_ceil(4)).map(|n| Write {
        offset: word(0x0400, n),
        value: u32::from_ne_bytes([PRIORITY; 4]),
    });
    let config = (from.div_euclid(16)..to.div_ceil(16)).map(|n| Write {
        offset: word(0x0c00, n),
        value: 0,
    });
    groups
        .chain(off)
        .chain(unpend)
        .chain(inactive)
        .chain(priorities)
        .chain(config)
}

/// A core's redistributor's SGI frame: its 32 interrupts in Group 1
/// non-secure, every one disabled, not pending and not active, all at
/// [`PRIORITY`]. Then `GICR_CTLR.RWP` is awaited ([`GICR_RWP`]) before
/// [`TIMER_ON`] (review of 771fd82c9).
pub fn redistributor() -> impl Iterator<Item = Write> {
    let head = [0x0080, 0x0180, 0x0280, 0x0380].map(|offset| Write {
        offset,
        value: u32::MAX,
    });
    let priorities = (0..8u32).map(|n| Write {
        offset: word(0x0400, n),
        value: u32::from_ne_bytes([PRIORITY; 4]),
    });
    head.into_iter().chain(priorities)
}

/// The software interrupt one core sends another to have it look at
/// its records, its queue and its deadlines (`Hardware::interrupt`,
/// `wake`, `retime` alike): the kernel's `Interrupt::Serve`.
pub const SERVE: u32 = 1;

/// The virtual timer's line and [`SERVE`] enabled at their core
/// (`GICR_ISENABLER0`), once the rest of the frame is written and
/// settled.
pub const TIMER_ON: Write = Write {
    offset: 0x0100,
    value: 1 << VIRTUAL_TIMER | 1 << SERVE,
};

/// `ICC_SGI1R_EL1` for software interrupt `number` to the one core
/// whose `MPIDR_EL1` affinity is `mpidr`: its `Aff3`, `Aff2` and `Aff1`
/// name the cluster, and the target list one bit of the sixteen for
/// its `Aff0`. None for an `Aff0` of 16 or more, which takes the range
/// selector this kernel does not use, or a number that is no SGI.
#[must_use]
pub const fn sgi(mpidr: u64, number: u32) -> Option<u64> {
    let aff0 = mpidr & 0xff;
    if aff0 >= 16 || number >= FIRST_PER_CORE {
        return None;
    }
    let aff1 = (mpidr >> 8) & 0xff;
    let aff2 = (mpidr >> 16) & 0xff;
    let aff3 = (mpidr >> 32) & 0xff;
    #[allow(clippy::as_conversions)]
    let number = number as u64;
    Some(aff3 << 48 | aff2 << 32 | number << 24 | aff1 << 16 | 1 << aff0)
}

/// `GICR_CTLR.RWP`: a write to `GICR_ICENABLER0` is still taking effect.
pub const GICR_RWP: u32 = 1 << 3;

/// What ends the timer's interrupt, in order: its line is level, so the
/// condition is cleared first (`CNTV_CTL_EL0` masked or off), then the
/// interrupt is ended whole ([`WHOLE`]); the other way round it is
/// pending again at once, and comes again as soon as `DAIF` opens
/// (review of 771fd82c9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerEnd {
    /// The timer off: its condition gone.
    Clear,
    /// Its end whole: `ICC_EOIR1_EL1`, then `ICC_DIR_EL1`.
    End,
}

/// [`TimerEnd`]'s order.
pub const TIMER_END: [TimerEnd; 2] = [TimerEnd::Clear, TimerEnd::End];

/// The priority bits the GIC implements, by `ICC_CTLR_EL1.PRIbits`
/// (bits 10:8, one less than them).
#[must_use]
pub const fn priority_bits(ctlr: u64) -> u64 {
    ((ctlr >> 8) & 0b111).saturating_add(1)
}

/// Whether the levels used here ([`PRIORITY`], [`PMR`]) are within what
/// is implemented: four bits, `0xa0` and `0xf0` both kept as they are.
/// Further levels must be chosen within [`priority_bits`].
#[must_use]
pub const fn priorities_fit(ctlr: u64) -> bool {
    priority_bits(ctlr) >= 4
}

/// `GICD_IROUTER<n>`'s offset and value to send shared interrupt
/// `number` to the core whose `MPIDR_EL1` is `mpidr`, none for one that
/// is not shared.
#[must_use]
pub fn route(number: u32, mpidr: u64) -> Option<(u64, u64)> {
    if !(FIRST_SHARED..SHARED_END).contains(&number) {
        return None;
    }
    let affinity = mpidr & 0xff_00ff_ffff; // Aff3 39:32, Aff2..Aff0 23:0
    Some((
        0x6000u64.saturating_add(u64::from(number).saturating_mul(8)),
        affinity,
    ))
}

/// Whether `GICR_TYPER` names the core whose `MPIDR_EL1` is `mpidr`:
/// its bits 63:32 are the core's affinity, `Aff3.Aff2.Aff1.Aff0`.
#[must_use]
pub const fn is_core(typer: u64, mpidr: u64) -> bool {
    let affinity = (mpidr & 0xff_ffff) | ((mpidr >> 32) & 0xff) << 24;
    typer >> 32 == affinity
}

/// Whether `GICR_TYPER` says it is the last redistributor (`Last`,
/// bit 4).
#[must_use]
pub const fn is_last(typer: u64) -> bool {
    typer & 1 << 4 != 0
}

/// The size of the redistributor whose `GICR_TYPER` this is: GICv4's,
/// with `VLPIS` (bit 1), has two more frames.
#[must_use]
pub const fn stride(typer: u64) -> u64 {
    if typer & 1 << 1 != 0 {
        REDISTRIBUTOR_BYTES_V4
    } else {
        REDISTRIBUTOR_BYTES
    }
}

/// What `ICC_IAR1_EL1` read: an interrupt to take, or nothing.
#[must_use]
pub fn taken(iar: u64) -> Option<u32> {
    let number = u32::try_from(iar & 0xff_ffff).unwrap_or(SPURIOUS);
    if (SHARED_END..=SPURIOUS).contains(&number) {
        None
    } else {
        Some(number)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    #[test]
    fn a_software_interrupt_names_one_core_by_its_affinity() {
        assert_eq!(sgi(0x8000_0001, SERVE), Some(1 << 24 | 0b10));
        assert_eq!(
            sgi(0x0000_0042_0003_0205, 7),
            Some(0x42 << 48 | 3 << 32 | 7 << 24 | 2 << 16 | 1 << 5)
        );
        assert_eq!(sgi(0x10, SERVE), None, "Aff0 of 16 takes a range");
        // Each target by its own MPIDR, IRM (bit 40) clear: never "every
        // core but this one"; MPIDR's bit 31 and MT bit 24 are not taken.
        for mpidr in [
            0x8000_0000u64,
            0x8000_000f,
            0x8100_0100,
            0x0000_0001_0000_0203,
        ] {
            let v = sgi(mpidr, SERVE).unwrap();
            assert_eq!(v >> 40 & 1, 0, "{mpidr:#x}");
            assert_eq!(v & 0xffff, 1 << (mpidr & 0xf), "{mpidr:#x}");
            assert_eq!(v >> 16 & 0xff, mpidr >> 8 & 0xff, "{mpidr:#x}");
            assert_eq!(v >> 32 & 0xff, mpidr >> 16 & 0xff, "{mpidr:#x}");
            assert_eq!(v >> 48 & 0xff, mpidr >> 32 & 0xff, "{mpidr:#x}");
            assert_eq!(v >> 24 & 0xf, u64::from(SERVE));
        }
        assert_eq!(sgi(0x8000_00ff, SERVE), None);
        assert_eq!(sgi(0, FIRST_PER_CORE), None);
    }

    #[test]
    fn the_distributor_s_writes_cover_its_shared_lines_alone() {
        // ITLinesNumber 2: 96 lines, 64 shared.
        assert_eq!(shared_lines(2), 64);
        assert_eq!(shared_lines(0x1f), SHARED_END - FIRST_SHARED);
        let writes: [Write; 34] = {
            let mut all = [Write {
                offset: 0,
                value: 0,
            }; 34];
            let mut n = 0;
            for w in distributor(FIRST_SHARED, FIRST_SHARED + 64) {
                all[n] = w;
                n += 1;
            }
            assert_eq!(n, 2 + 2 + 2 + 2 + 16 + 4);
            all
        };
        // Groups of 32..96: the second and third words, none of the first.
        assert_eq!(
            writes[0],
            Write {
                offset: 0x84,
                value: u32::MAX
            }
        );
        assert_eq!(writes[1].offset, 0x88);
        // Disabled, not pending.
        assert_eq!(writes[2].offset, 0x184);
        assert_eq!(writes[4].offset, 0x284);
        // Not active.
        assert_eq!(writes[6].offset, 0x384);
        // Priorities of 32..96: bytes 32..96, sixteen words from 0x420.
        assert_eq!(writes[8].offset, 0x420);
        assert_eq!(writes[23].offset, 0x45c);
        assert_eq!(writes[8].value, 0xa0a0_a0a0);
        // Configuration: two bits each, words 2 to 5.
        assert_eq!(writes[24].offset, 0xc08);
        assert_eq!(writes[27].offset, 0xc14);
        // Nothing enabled.
        assert!(!writes.iter().any(|w| (0x100..0x180).contains(&w.offset)));
    }

    #[test]
    fn a_core_enables_its_timer_and_the_serve_interrupt_alone() {
        assert!(!redistributor().any(|w| (0x100..0x180).contains(&w.offset)));
        assert!(redistributor().any(|w| w.offset == 0x380), "made inactive");
        assert!(redistributor().any(|w| w.offset == 0x180), "disabled");
        assert_eq!(
            TIMER_ON,
            Write {
                offset: 0x100,
                value: 1 << 27 | 1 << 1
            }
        );
    }

    #[test]
    fn routes_and_redistributors_by_affinity() {
        let mpidr = 0x8000_0000 | 0x01_02_03 | 0x04 << 32;
        assert_eq!(route(32, mpidr), Some((0x6100, 0x04_0001_0203)));
        assert_eq!(route(31, mpidr), None);
        assert_eq!(route(1020, mpidr), None);
        assert!(is_core(0x0401_0203_0000_0000, mpidr));
        assert!(!is_core(0x0001_0203_0000_0000, mpidr));
        assert!(is_last(1 << 4));
        assert_eq!(stride(0), REDISTRIBUTOR_BYTES);
        assert_eq!(stride(2), REDISTRIBUTOR_BYTES_V4);
    }

    #[test]
    fn the_timer_s_condition_is_cleared_before_its_end() {
        let clear = TIMER_END
            .iter()
            .position(|s| *s == TimerEnd::Clear)
            .unwrap();
        let end = TIMER_END.iter().position(|s| *s == TimerEnd::End).unwrap();
        assert!(clear < end);
    }

    #[test]
    fn priority_bits_are_read_and_checked() {
        assert_eq!(priority_bits(0b100 << 8), 5);
        assert!(priorities_fit(0b100 << 8));
        assert!(priorities_fit(0b011 << 8));
        assert!(!priorities_fit(0b010 << 8));
    }

    #[test]
    fn special_numbers_are_nothing_to_take() {
        assert_eq!(taken(27), Some(27));
        assert_eq!(taken(1019), Some(1019));
        for special in 1020..=1023 {
            assert_eq!(taken(special), None);
        }
        assert_eq!(taken(8192), Some(8192), "a message's number");
    }
}
