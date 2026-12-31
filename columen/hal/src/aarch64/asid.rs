//! Address space identifiers on arm64: how many bits the processor has
//! (`ID_AA64MMFR0_EL1.ASIDBits`), where one goes (`TTBR0_EL1[63:48]`,
//! with `TCR_EL1.A1` clear and `TCR_EL1.AS` set for sixteen bits), and
//! how a space's top table is loaded with its number ([`load`]).
//!
//! The kernel's rule (2026-12-31, review A64-13 (a)): the kernel proper
//! gives each space its number when it is made, the lowest free one or
//! [`SHARED`] when none is, and has it back when the space is let go,
//! after every core has answered. Number 0 is shared, by the empty root
//! too, which maps nothing: a core forgets what it holds for it each
//! time it loads a space with it, so two spaces that share it never see
//! each other's translations.

/// `ID_AA64MMFR0_EL1.ASIDBits`, bits 7:4.
const ASID_BITS_SHIFT: u32 = 4;
/// `TCR_EL1.AS`: ASIDs of sixteen bits.
pub const TCR_AS: u64 = 1 << 36;
/// `TCR_EL1.A1`: the ASID from `TTBR1_EL1`; kept clear, it is
/// `TTBR0_EL1`'s.
pub const TCR_A1: u64 = 1 << 22;
/// Where the ASID is in `TTBR0_EL1`.
const TTBR_ASID_SHIFT: u32 = 48;
/// The bits of `TTBR0_EL1` that are the table's address.
const TTBR_TABLE: u64 = 0x0000_ffff_ffff_fffe;
/// The shared number: the empty root's, and a space's when no other
/// is free.
pub const SHARED: u16 = 0;
/// The most numbers the kernel gives at first besides [`SHARED`],
/// whatever the processor has.
pub const AT_FIRST: u16 = 255;

/// How many bits an ASID has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    /// 256 of them.
    Eight,
    /// 65536 of them.
    Sixteen,
}

impl Size {
    /// The size `ID_AA64MMFR0_EL1` says. A value the architecture does
    /// not define is taken as eight bits, which every processor has.
    #[must_use]
    pub const fn of(mmfr0: u64) -> Size {
        match (mmfr0 >> ASID_BITS_SHIFT) & 0xf {
            0b0010 => Size::Sixteen,
            _ => Size::Eight,
        }
    }

    /// How many ASIDs there are, the empty root's among them.
    #[must_use]
    pub const fn count(self) -> u32 {
        match self {
            Size::Eight => 1 << 8,
            Size::Sixteen => 1 << 16,
        }
    }

    /// How many numbers the kernel may give besides [`SHARED`]: at most
    /// [`AT_FIRST`], and fewer if the processor has fewer.
    #[must_use]
    pub const fn to_give(self) -> u16 {
        match self {
            Size::Eight => 255,
            Size::Sixteen => AT_FIRST,
        }
    }

    /// What `TCR_EL1` takes for it: `AS` set for sixteen bits, `A1`
    /// clear either way.
    #[must_use]
    pub const fn tcr(self) -> u64 {
        match self {
            Size::Eight => 0,
            Size::Sixteen => TCR_AS,
        }
    }
}

/// `TTBR0_EL1` for a top table at `table` with `asid`: the root and the
/// ASID in one write. An ASID wider than `size` is cut to it (with
/// eight bits the processor must find the rest nought: Arm ARM,
/// `TTBR0_EL1`).
#[must_use]
pub fn ttbr0(table: u64, asid: u16, size: Size) -> u64 {
    let asid = match size {
        Size::Eight => asid & 0xff,
        Size::Sixteen => asid,
    };
    (table & TTBR_TABLE) | u64::from(asid) << TTBR_ASID_SHIFT
}

/// `TTBR0_EL1.CnP` and `TTBR1_EL1.CnP`: translations shared between
/// cores. Kept clear: what a core forgets is its own (review of the
/// ASID rule, Low).
pub const CNP: u64 = 1;

/// What is wrong with how the entry left the ASIDs, if anything:
/// `TCR_EL1.AS` not what `ID_AA64MMFR0_EL1.ASIDBits` says, `A1` set, or
/// `CnP` set in either table register.
#[must_use]
pub fn wrong(mmfr0: u64, tcr: u64, ttbr: [u64; 2]) -> Option<&'static str> {
    if tcr & TCR_AS != Size::of(mmfr0).tcr() {
        return Some("TCR_EL1.AS is not what ASIDBits says");
    }
    if tcr & TCR_A1 != 0 {
        return Some("TCR_EL1.A1 takes the ASID from TTBR1_EL1");
    }
    if ttbr.iter().any(|t| t & CNP != 0) {
        return Some("a table register shares translations between cores (CnP)");
    }
    None
}

/// One step of loading `TTBR0_EL1`, as [`Core::load_program_root`]
/// of `columen-arch-aarch64` runs them, in order.
///
/// [`Core::load_program_root`]: ../../../columen_arch_aarch64/struct.Core.html
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// `MSR TTBR0_EL1`, with this value ([`ttbr0`]).
    Root(u64),
    /// `ISB`: what follows walks from the root just written.
    Isb,
    /// `TLBI ASIDE1`: this core forgets what it holds for the number.
    Forget(u16),
    /// `DSB NSH`: the forgetting is done before what follows.
    Dsb,
}

/// The steps of a load; the ones past the count are none.
pub type Steps = [Option<Step>; 6];

/// The steps that load the top table at `table`, numbered `asid`, on
/// this core; `empty` is the empty root's table.
///
/// A number of its own needs nothing forgotten: what the core holds for
/// it is the space's own, as the kernel proper makes every core forget
/// what a space loses before the number is given again. Nor does the
/// empty root, which maps nothing, and while it is in the kernel touches
/// no program's address.
///
/// A space with [`SHARED`] is loaded so that nothing of another's can
/// be walked back in under the number (review, 2026-12-31): the empty
/// root goes in first, and only then is the number forgotten, and the
/// space's root after that. Forgotten while the old root is in, a walk
/// the processor makes on its own (speculatively) could bring the old
/// space's entries back under the number before the new root is
/// written, and the new space would then find them. Between the first
/// and the last step the kernel runs on `TTBR1_EL1`'s global entries
/// alone, and touches no address of a program's; it returns to one
/// (`ERET`) only after the last.
#[must_use]
pub fn load(table: u64, asid: u16, empty: u64, size: Size) -> Steps {
    let root = ttbr0(table, asid, size);
    if asid != SHARED || table == empty {
        return [
            Some(Step::Root(root)),
            Some(Step::Isb),
            None,
            None,
            None,
            None,
        ];
    }
    if cfg!(feature = "plant-forget-first") {
        return forgetting_first(root);
    }
    [
        Some(Step::Root(ttbr0(empty, SHARED, size))),
        Some(Step::Isb),
        Some(Step::Forget(SHARED)),
        Some(Step::Dsb),
        Some(Step::Root(root)),
        Some(Step::Isb),
    ]
}

/// A plant's order (`plant-forget-first`): the number forgotten while
/// the old root is still in, which [`keeps_apart`] refuses.
#[must_use]
pub fn forgetting_first(root: u64) -> Steps {
    [
        Some(Step::Forget(SHARED)),
        Some(Step::Dsb),
        Some(Step::Root(root)),
        Some(Step::Isb),
        None,
        None,
    ]
}

/// Whether a load keeps spaces that share a number apart: every root
/// written with [`SHARED`] that is not `empty` comes after the number
/// was forgotten, with a `DSB` between; and when the number is
/// forgotten the root in is `empty`, with an `ISB` since it went in. A
/// load that writes no shared root needs nothing.
#[must_use]
pub fn keeps_apart(steps: &Steps, empty: u64) -> bool {
    let empty = empty & TTBR_TABLE;
    // The root in, whether an `ISB` came after it, and whether the
    // number has been forgotten (and the `DSB` after it).
    let (mut root, mut seen, mut forgotten, mut done) = (None::<u64>, false, false, false);
    for step in steps.iter().flatten() {
        match *step {
            Step::Root(value) => {
                let shared = value >> TTBR_ASID_SHIFT == u64::from(SHARED);
                if shared && value & TTBR_TABLE != empty && !(forgotten && done) {
                    return false;
                }
                (root, seen) = (Some(value), false);
            }
            Step::Isb => seen = true,
            Step::Forget(SHARED) => {
                if root.map(|r| r & TTBR_TABLE) != Some(empty) || !seen {
                    return false;
                }
                (forgotten, done) = (true, false);
            }
            Step::Forget(_) => {}
            Step::Dsb => done = forgotten,
        }
    }
    true
}

/// What one core forgets when it answers a record of the kernel's that
/// a space was destroyed (`Hardware::forget_space`), on that core alone
/// and for the space's number only, then `DSB NSH` and `ISB`: a
/// destroyed space's entries are never cleared with an order, so this
/// is all that forgets them. What a mapping's entries held is forgotten
/// by the broadcast at the table writer's order (`order::plan`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forgets {
    /// `TLBI VAE1` with this operand: one page of one number, every
    /// level of its walk (never `VALE1`, which would leave the tables
    /// above).
    Page(u64),
    /// `TLBI ASIDE1` with this operand: everything of one number.
    Number(u64),
}

/// The operand of `TLBI ASIDE1` or `VAE1`: the number in bits 63:48.
fn operand(number: u16, size: Size) -> u64 {
    ttbr0(0, number, size)
}

/// What a core forgets of a whole space: its number ([`forgotten`]).
#[must_use]
pub fn forget_space(number: u8, size: Size) -> Forgets {
    Forgets::Number(operand(forgotten(number), size))
}

/// The number a space is loaded as: the kernel's
/// (`Header::space_number`), or, in a test image built `all-shared`,
/// [`SHARED`] for every space.
#[must_use]
pub fn as_loaded(number: u8) -> u16 {
    if cfg!(feature = "all-shared") {
        SHARED
    } else {
        u16::from(number)
    }
}

/// The number a space's translations are forgotten by: the one it is
/// loaded as, or, in a test image's plant (`plant-wrong-number`), the
/// one after it.
#[must_use]
pub fn forgotten(number: u8) -> u16 {
    let number = as_loaded(number);
    if cfg!(feature = "plant-wrong-number") {
        number.wrapping_add(1)
    } else {
        number
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_is_read_from_mmfr0() {
        assert_eq!(Size::of(0), Size::Eight);
        assert_eq!(Size::of(0x20), Size::Sixteen);
        assert_eq!(Size::of(0x2f), Size::Sixteen, "PARange beside it");
        assert_eq!(Size::of(0x10), Size::Eight, "reserved is eight");
        assert_eq!(Size::Sixteen.tcr(), TCR_AS);
        assert_eq!(Size::Eight.tcr(), 0);
        assert_eq!(Size::Sixteen.tcr() & TCR_A1, 0);
    }

    #[test]
    fn the_root_and_the_asid_are_one_word() {
        assert_eq!(
            ttbr0(0x4018_2000, 0x1234, Size::Sixteen),
            0x1234_0000_4018_2000
        );
        assert_eq!(
            ttbr0(0x4018_2000, 0x1234, Size::Eight),
            0x0034_0000_4018_2000
        );
        // CnP and bits above the address are not the table's.
        assert_eq!(
            ttbr0(0xffff_0000_4018_2001, 1, Size::Sixteen),
            0x0001_0000_4018_2000
        );
        assert_eq!(ttbr0(0x4018_2000, SHARED, Size::Sixteen), 0x4018_2000);
    }

    #[test]
    fn the_entrys_asid_setting_is_checked() {
        assert_eq!(wrong(0x20, TCR_AS, [0, 0]), None);
        assert_eq!(wrong(0, 0, [0x4000_0000, 0x4000_1000]), None);
        assert!(
            wrong(0x20, 0, [0, 0]).is_some(),
            "sixteen bits and AS clear"
        );
        assert!(wrong(0, TCR_AS, [0, 0]).is_some(), "eight bits and AS set");
        assert!(wrong(0, TCR_A1, [0, 0]).is_some());
        assert!(wrong(0, 0, [CNP, 0]).is_some());
        assert!(wrong(0, 0, [0, CNP]).is_some());
    }

    const EMPTY: u64 = 0x4010_0000;
    const TABLE: u64 = 0x4300_0000;

    #[test]
    fn a_shared_number_is_forgotten_with_the_empty_root_in() {
        let size = Size::Sixteen;
        let steps = load(TABLE, SHARED, EMPTY, size);
        assert_eq!(
            steps,
            [
                Some(Step::Root(EMPTY)),
                Some(Step::Isb),
                Some(Step::Forget(SHARED)),
                Some(Step::Dsb),
                Some(Step::Root(TABLE)),
                Some(Step::Isb),
            ]
        );
        assert!(keeps_apart(&steps, EMPTY));
        // The plant's order, and any other that forgets with another
        // root in, or writes the space's root before the number is
        // forgotten, are refused.
        assert!(!keeps_apart(&forgetting_first(TABLE), EMPTY));
        let mut no_isb = steps;
        no_isb[1] = None;
        assert!(!keeps_apart(&no_isb, EMPTY));
        let mut no_dsb = steps;
        no_dsb[3] = None;
        assert!(!keeps_apart(&no_dsb, EMPTY));
        let mut no_forget = steps;
        no_forget[2] = None;
        assert!(!keeps_apart(&no_forget, EMPTY));
        let forget_with_old: Steps = [
            Some(Step::Root(TABLE + 0x1000)),
            Some(Step::Isb),
            Some(Step::Forget(SHARED)),
            Some(Step::Dsb),
            Some(Step::Root(TABLE)),
            Some(Step::Isb),
        ];
        assert!(!keeps_apart(&forget_with_old, EMPTY));
    }

    #[test]
    fn a_number_of_its_own_and_the_empty_root_are_written_alone() {
        for (table, asid) in [(TABLE, 7), (EMPTY, SHARED)] {
            let steps = load(table, asid, EMPTY, Size::Eight);
            let root = ttbr0(table, asid, Size::Eight);
            assert_eq!(
                steps,
                [
                    Some(Step::Root(root)),
                    Some(Step::Isb),
                    None,
                    None,
                    None,
                    None
                ]
            );
            assert!(keeps_apart(&steps, EMPTY));
        }
    }

    #[test]
    fn a_space_is_forgotten_by_its_number() {
        assert_eq!(
            forget_space(3, Size::Sixteen),
            Forgets::Number(0x0003_0000_0000_0000)
        );
        assert_eq!(forget_space(0, Size::Sixteen), Forgets::Number(0));
        assert_eq!(
            forget_space(0xff, Size::Eight),
            Forgets::Number(0x00ff_0000_0000_0000)
        );
    }

    #[test]
    fn at_most_255_numbers_are_given_at_first() {
        assert_eq!(Size::Eight.to_give(), 255);
        assert_eq!(Size::Sixteen.to_give(), 255);
    }
}
