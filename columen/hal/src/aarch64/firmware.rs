//! What the boot asks of the firmware and of the counter, and how it
//! judges the answers (the note on arm64 §4, "What Vaahana showed of
//! it"): PSCI is checked by calling it, the counter and the virtual
//! timer by using them, each once after the step from EL2 and before
//! any second core starts.

/// PSCI `PSCI_VERSION` (DEN 0022).
pub const PSCI_VERSION: u64 = 0x8400_0000;
/// PSCI `SYSTEM_OFF`.
pub const SYSTEM_OFF: u64 = 0x8400_0008;
/// PSCI `CPU_ON`, 64-bit: start the core whose `MPIDR_EL1` affinity
/// is `x1` at the physical address `x2`, with `x3` in its `x0`. It
/// answers 0 for started; [`ALREADY_ON`] and the rest are negative.
pub const CPU_ON: u64 = 0xc400_0003;
/// `CPU_ON`'s answer for a core that runs already.
pub const ALREADY_ON: u64 = 0xffff_ffff_ffff_fffc;

/// What a PSCI call answered, by name (DEN 0022, the return codes).
#[must_use]
pub const fn psci_answer(answer: u64) -> &'static str {
    match answer {
        0 => "SUCCESS",
        0xffff_ffff_ffff_ffff => "NOT_SUPPORTED",
        0xffff_ffff_ffff_fffe => "INVALID_PARAMETERS",
        0xffff_ffff_ffff_fffd => "DENIED",
        0xffff_ffff_ffff_fffc => "ALREADY_ON",
        0xffff_ffff_ffff_fffb => "ON_PENDING",
        0xffff_ffff_ffff_fffa => "INTERNAL_FAILURE",
        0xffff_ffff_ffff_fff9 => "NOT_PRESENT",
        0xffff_ffff_ffff_fff8 => "DISABLED",
        0xffff_ffff_ffff_fff7 => "INVALID_ADDRESS",
        _ => "something PSCI does not answer",
    }
}
/// Vaahana's test exit (`vaahana run --test-exit`): a fast call in the
/// vendor hypervisor range, `x1` the run's status. Only test images
/// make it.
pub const VAAHANA_TEST_EXIT: u64 = 0xc600_0100;

/// Whether `PSCI_VERSION` answered with a version Columen can use: 1.0
/// or later. Errors are negative, so their top bit is set; a major
/// version is bits 30:16.
#[must_use]
pub const fn version_usable(answer: u64) -> bool {
    answer >> 31 == 0 && answer >> 16 >= 1
}

/// The virtual timer is armed this many counts ahead: a thousandth of a
/// second at the counter's rate, at least one count.
#[must_use]
pub const fn timer_ahead(rate: u64) -> u64 {
    let ahead = rate / 1000;
    if ahead == 0 {
        1
    } else {
        ahead
    }
}

/// How long the boot waits for the timer before it says it did not
/// fire: a hundredth of a second, ten times what it was armed for.
#[must_use]
pub const fn timer_bound(rate: u64) -> u64 {
    timer_ahead(rate).saturating_mul(10)
}

/// What is wrong with the counter and the timer, if anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Time {
    /// The counter's rate reads as 0.
    NoRate,
    /// The counter did not move while the timer was waited for.
    Still,
    /// The timer did not fire within [`timer_bound`].
    NotFired,
}

/// Judge the counter and timer: the rate, the count before the timer
/// was armed and once waiting ended, and whether it fired.
#[must_use]
pub const fn time_wrong(rate: u64, before: u64, after: u64, fired: bool) -> Option<Time> {
    if rate == 0 {
        Some(Time::NoRate)
    } else if after <= before {
        Some(Time::Still)
    } else if !fired {
        Some(Time::NotFired)
    } else {
        None
    }
}

/// `ID_AA64PFR0_EL1.EL3`: whether the processor has EL3, printed as the
/// likely reason when PSCI does not answer from EL1.
#[must_use]
pub const fn has_el3(pfr0: u64) -> bool {
    (pfr0 >> 12) & 0xf != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_answer_of_cpu_on_is_named() {
        assert_eq!(psci_answer(0), "SUCCESS");
        assert_eq!(psci_answer(ALREADY_ON), "ALREADY_ON");
        assert_eq!(psci_answer((-2i64).cast_unsigned()), "INVALID_PARAMETERS");
        assert_eq!(psci_answer((-3i64).cast_unsigned()), "DENIED");
        assert_eq!(psci_answer((-5i64).cast_unsigned()), "ON_PENDING");
        assert_eq!(psci_answer(7), "something PSCI does not answer");
    }

    #[test]
    fn versions_from_one_on_are_usable_and_errors_are_not() {
        assert!(version_usable(0x1_0000));
        assert!(version_usable(0x1_0001));
        assert!(!version_usable(0x0_0002));
        // NOT_SUPPORTED, as a 64-bit register holds it.
        assert!(!version_usable(u64::MAX));
        assert!(!version_usable(0xffff_ffff));
    }

    #[test]
    fn the_timer_is_armed_for_a_millisecond_and_waited_for_ten() {
        assert_eq!(timer_ahead(24_000_000), 24_000);
        assert_eq!(timer_bound(24_000_000), 240_000);
        assert_eq!(timer_ahead(999), 1);
        assert_eq!(timer_bound(u64::MAX), (u64::MAX / 1000).saturating_mul(10));
        assert_eq!(timer_bound(u64::MAX / 2), u64::MAX / 2 / 1000 * 10);
    }

    #[test]
    fn time_is_judged_in_order() {
        assert_eq!(time_wrong(0, 1, 2, true), Some(Time::NoRate));
        assert_eq!(time_wrong(24, 5, 5, true), Some(Time::Still));
        assert_eq!(time_wrong(24, 5, 6, false), Some(Time::NotFired));
        assert_eq!(time_wrong(24, 5, 6, true), None);
    }

    #[test]
    fn el3_is_read_from_bits_15_to_12() {
        // What Vaahana's HVF guest reports.
        assert!(!has_el3(0x1101_0000_1111_0011));
        assert!(has_el3(0x1000));
    }
}
