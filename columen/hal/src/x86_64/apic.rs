//! The processor's own interrupt controller in x2APIC mode: turning
//! it on, and the commands that start another processor (hardware
//! layer design §5c, H4-3 to H4-5; quirks register §5d, Q-1, Q-2,
//! Q-7). What is written where and in which order; the registers and
//! the waiting are the caller's.

use crate::x86_64::features::control::Registers;

/// The registers, by number.
pub mod msr {
    /// Where the controller is, and whether it is on and in which
    /// mode.
    pub const BASE: u32 = 0x1b;
    /// The processor's number at the controller.
    pub const ID: u32 = 0x802;
    /// The controller's version, and how many local vectors it has.
    pub const VERSION: u32 = 0x803;
    /// Below which priority interrupts are held back.
    pub const TASK_PRIORITY: u32 = 0x808;
    /// Written to say an interrupt was handled.
    pub const END: u32 = 0x80b;
    /// The first of the eight registers that say which vectors'
    /// interrupts the processor has taken and not yet said were
    /// handled: 32 vectors each, the lowest in the lowest bit.
    pub const IN_SERVICE: u32 = 0x810;
    /// The first of the eight that say which it has yet to take.
    pub const REQUESTED: u32 = 0x820;
    /// The spurious vector, and the controller's software switch.
    pub const SPURIOUS: u32 = 0x80f;
    /// The timer's local vector.
    pub const TIMER: u32 = 0x832;
    /// The count of the time stamp counter at which the timer
    /// interrupts, in the mode [`super::timer`] puts it in; nought
    /// for never. Not one of the controller's own registers: the
    /// processor has it where it says so
    /// ([`crate::x86_64::features::Feature::TscDeadline`]).
    pub const DEADLINE: u32 = 0x6e0;
    /// The count the timer counts down from, in the mode
    /// [`super::timer_once`] puts it in: writing it starts the
    /// timer, nought stops it.
    pub const INITIAL: u32 = 0x838;
    /// Where that count stands. Read only.
    pub const CURRENT: u32 = 0x839;
    /// By how much the timer's clock is divided before it counts.
    pub const DIVIDE: u32 = 0x83e;
    /// The command that interrupts another processor.
    pub const COMMAND: u32 = 0x830;
    /// The local vectors, with the lowest number of local vectors a
    /// controller must say it has (less one) for each to be there:
    /// the timer, the two pins and the error vector are always
    /// there.
    pub const LOCAL: [(u32, u64); 7] = [
        (0x832, 0),
        (0x835, 0),
        (0x836, 0),
        (0x837, 0),
        (0x834, 4),
        (0x833, 5),
        (0x82f, 6),
    ];
}

/// The controller is on.
pub const ENABLED: u64 = 1 << 11;
/// It is in x2APIC mode: registers, not memory.
pub const X2: u64 = 1 << 10;
/// A local vector that delivers nothing.
pub const MASKED: u64 = 1 << 16;
/// In a local vector, what only the controller sets: an interrupt
/// not yet delivered, and a pin's interrupt not yet answered.
pub const STANDING: u64 = 1 << 12 | 1 << 14;
/// The software switch in the spurious vector's register.
pub const SWITCH: u64 = 1 << 8;
/// The vector the controller raises when an interrupt went away
/// before it was delivered. The handler does nothing, and does not
/// say it was handled.
pub const SPURIOUS_VECTOR: u8 = 0xff;

/// Why the controller is not on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// The base register did not take the two bits: what it holds.
    Mode(u64),
    /// The controller says another number for this processor than
    /// the processor does.
    Number {
        /// What CPUID said.
        said: u32,
        /// What the controller's register holds.
        read: u64,
    },
    /// The spurious vector's register did not take its value.
    Spurious(u64),
    /// A local vector does not read as masked: its register, and
    /// what it holds. With one of the processor's own two pins open,
    /// an interrupt reaches the processor that no IOMMU has judged
    /// (review finding C-H5-27).
    Local(u32, u64),
}

/// Turn the controller on for the processor whose number is `said`:
/// x2APIC mode, every local vector masked, no priority held back,
/// the spurious vector set and the switch on.
///
/// Bits of the base register are only ever set (quirks register,
/// Q-7): where the firmware left the controller in x2APIC mode
/// nothing is written there.
///
/// # Errors
/// [`Refused`] where a register does not hold what was written or
/// the controller's number is not the processor's.
pub fn on(r: &mut impl Registers, said: u32) -> Result<(), Refused> {
    let both = ENABLED | X2;
    let base = r.msr(msr::BASE);
    if base & both != both {
        r.set_msr(msr::BASE, base | both);
        let now = r.msr(msr::BASE);
        if now & both != both {
            return Err(Refused::Mode(now));
        }
    }
    let read = r.msr(msr::ID);
    if read != u64::from(said) {
        return Err(Refused::Number { said, read });
    }
    let most = (r.msr(msr::VERSION) >> 16) & 0xff;
    for (register, needs) in msr::LOCAL {
        if most >= needs {
            r.set_msr(register, MASKED);
            // Read back, but for what the controller alone sets: an
            // interrupt it has yet to deliver (bit 12) and one a pin
            // still holds (bit 14).
            let now = r.msr(register);
            if now & !STANDING != MASKED {
                return Err(Refused::Local(register, now));
            }
        }
    }
    r.set_msr(msr::TASK_PRIORITY, 0);
    let spurious = SWITCH | u64::from(SPURIOUS_VECTOR);
    r.set_msr(msr::SPURIOUS, spurious);
    let now = r.msr(msr::SPURIOUS);
    if now & (SWITCH | 0xff) != spurious {
        return Err(Refused::Spurious(now));
    }
    Ok(())
}

/// The timer's mode in its local vector's register: it interrupts
/// once, when the time stamp counter reaches the count in
/// [`msr::DEADLINE`].
const BY_DEADLINE: u64 = 0b10 << 17;

/// Set the controller's timer to interrupt at `vector` when the time
/// stamp counter reaches a count that is written later, and to no
/// count yet. After [`on`], on a processor that has the mode
/// ([`crate::x86_64::features::Feature::TscDeadline`]).
///
/// # Errors
/// [`Refused::Local`] where the register does not hold what was
/// written: the timer would be masked, or count in another way.
pub fn timer(r: &mut impl Registers, vector: u8) -> Result<(), Refused> {
    let want = BY_DEADLINE | u64::from(vector);
    r.set_msr(msr::TIMER, want);
    let now = r.msr(msr::TIMER);
    if now & !STANDING != want {
        return Err(Refused::Local(msr::TIMER, now));
    }
    r.set_msr(msr::DEADLINE, 0);
    Ok(())
}

/// The timer's clock divided by 16, as [`msr::DIVIDE`] says it: at a
/// clock of a thousand million a second the count's 32 bits reach
/// about a minute, in steps of 16 thousand-millionths.
const BY_SIXTEEN: u64 = 0b0011;

/// Set the controller's timer to interrupt at `vector` once, when a
/// count that is written later ([`msr::INITIAL`]) has run down, and
/// to no count yet. For a processor without the mode [`timer`]
/// needs. `masked` for the measuring of the timer's rate, where it
/// must count and interrupt nothing.
///
/// # Errors
/// [`Refused::Local`] where a register does not hold what was
/// written.
pub fn timer_once(r: &mut impl Registers, vector: u8, masked: bool) -> Result<(), Refused> {
    r.set_msr(msr::INITIAL, 0);
    r.set_msr(msr::DIVIDE, BY_SIXTEEN);
    let divide = r.msr(msr::DIVIDE);
    if divide & 0b1011 != BY_SIXTEEN {
        return Err(Refused::Local(msr::DIVIDE, divide));
    }
    let want = u64::from(vector) | if masked { MASKED } else { 0 };
    r.set_msr(msr::TIMER, want);
    let now = r.msr(msr::TIMER);
    if now & !STANDING != want {
        return Err(Refused::Local(msr::TIMER, now));
    }
    Ok(())
}

/// How fast a timer that counts down counts, against the time stamp
/// counter: how many counts it makes in 2^32 of the counter's. From
/// one measurement: it made `timer` counts while the counter made
/// `counter`. Rounded up: a higher rate sets more counts for the same
/// time ahead, so a timer that is set by it is late rather than
/// early. None for a measurement that says nothing.
#[must_use]
pub fn once_rate(timer: u32, counter: u64) -> Option<core::num::NonZeroU64> {
    if timer == 0 {
        return None;
    }
    if counter == 0 {
        return None;
    }
    let scaled = u128::from(timer) << 32;
    let rate = scaled.div_ceil(u128::from(counter));
    core::num::NonZeroU64::new(u64::try_from(rate).ok()?)
}

/// What to write to [`msr::INITIAL`] so that the timer interrupts
/// when the time stamp counter has made `ahead` more counts: rounded
/// up and one more, since the timer's clock is not in step with the
/// counter, so that the interrupt
/// comes at the count or after it. Never nought, which would stop
/// the timer: a count that has come interrupts at once. At most what
/// the register holds: a count further ahead than that interrupts
/// early, and whoever is interrupted sets it again for what is left.
#[must_use]
pub fn once_count(rate: core::num::NonZeroU64, ahead: u64) -> u32 {
    let counts = u128::from(ahead)
        .saturating_mul(u128::from(rate.get()))
        .saturating_add((1 << 32) - 1)
        >> 32;
    u32::try_from(counts.saturating_add(1)).unwrap_or(u32::MAX)
}

/// The command words. The processor that is meant is in the upper
/// half; always one processor by its number, never a group.
pub mod command {
    const ASSERT: u64 = 1 << 14;
    const LEVEL: u64 = 1 << 15;
    const INIT: u64 = 5 << 8;
    const START: u64 = 6 << 8;
    const NMI: u64 = 4 << 8;

    fn to(id: u32) -> u64 {
        u64::from(id) << 32
    }

    /// Reset the processor: it stops and waits for a start-up.
    #[must_use]
    pub fn init(id: u32) -> u64 {
        to(id) | INIT | LEVEL | ASSERT
    }

    /// The end of that reset, for the processors that want to be
    /// told.
    #[must_use]
    pub fn init_end(id: u32) -> u64 {
        to(id) | INIT | LEVEL
    }

    /// Start at the page of this number, which is below 256.
    #[must_use]
    pub fn start(id: u32, page: u8) -> u64 {
        to(id) | START | ASSERT | u64::from(page)
    }

    /// The interrupt nothing holds back: for stopping the machine.
    #[must_use]
    pub fn nmi(id: u32) -> u64 {
        to(id) | NMI | ASSERT
    }

    /// An interrupt at a vector.
    #[must_use]
    pub fn fixed(id: u32, vector: u8) -> u64 {
        to(id) | u64::from(vector)
    }
}

/// Reset the processor `id` and leave it so: it waits for a start-up
/// that is not sent, with nothing of the kernel's loaded and nothing
/// that wakes it. For one that arrived and is left out (review of
/// 598d00f, finding C-H4-9).
pub fn park(s: &mut impl Starter, id: u32) {
    s.command(command::init(id));
    s.command(command::init_end(id));
    s.wait(AFTER_INIT);
}

/// What starting a processor needs of the machine.
pub trait Starter {
    /// Write the command register.
    fn command(&mut self, word: u64);
    /// Let this many microseconds pass.
    fn wait(&mut self, micros: u64);
    /// Whether the processor has written its word.
    fn answered(&mut self) -> bool;
}

/// Microseconds after the reset before the start-up.
pub const AFTER_INIT: u64 = 10_000;
/// Microseconds after each start-up.
pub const AFTER_START: u64 = 200;
/// Microseconds between looks for the answer.
pub const LOOK: u64 = 100;
/// Microseconds a processor has to answer, on a machine.
pub const ANSWER: u64 = 100_000;
/// And where a hypervisor may not run it at once (quirks register,
/// Q-2).
pub const ANSWER_HOSTED: u64 = 5_000_000;

/// The start page cannot be named in a start-up: not below 1 MiB, or
/// not a page's address.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BadPage(pub u64);

/// Start the processor `id` at the page at `page`: reset, the end of
/// the reset, 10 ms, start-up, 200 µs, start-up again, 200 µs, then
/// looks for its answer. Whether it answered. One that did not is
/// reset once more, so that it waits for a start-up with nothing
/// running, and is left so.
///
/// # Errors
/// [`BadPage`], and nothing sent.
pub fn start(s: &mut impl Starter, id: u32, page: u64, hosted: bool) -> Result<bool, BadPage> {
    let number = u8::try_from(page >> 12).map_err(|_| BadPage(page))?;
    if page & 0xfff != 0 || number == 0 {
        return Err(BadPage(page));
    }
    s.command(command::init(id));
    s.command(command::init_end(id));
    s.wait(AFTER_INIT);
    for _ in 0..2 {
        s.command(command::start(id, number));
        s.wait(AFTER_START);
    }
    let looks = if hosted { ANSWER_HOSTED } else { ANSWER }.wrapping_div(LOOK);
    for _ in 0..looks {
        if s.answered() {
            return Ok(true);
        }
        s.wait(LOOK);
    }
    if s.answered() {
        return Ok(true);
    }
    s.command(command::init(id));
    Ok(false)
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    /// A controller: its registers, every write in order, and bits
    /// that do not stay.
    #[derive(Default)]
    struct Controller {
        held: BTreeMap<u32, u64>,
        writes: Vec<(u32, u64)>,
        /// Bits of a register that are lost when written.
        lost: BTreeMap<u32, u64>,
        /// Bits of a register that read as set whatever is written.
        sticks: BTreeMap<u32, u64>,
    }

    impl Registers for Controller {
        fn cr0(&self) -> u64 {
            0
        }
        fn set_cr0(&mut self, _: u64) {}
        fn cr4(&self) -> u64 {
            0
        }
        fn set_cr4(&mut self, _: u64) {}
        fn msr(&self, number: u32) -> u64 {
            *self.held.get(&number).unwrap_or(&0)
        }
        fn set_msr(&mut self, number: u32, value: u64) {
            self.writes.push((number, value));
            let lost = *self.lost.get(&number).unwrap_or(&0);
            let sticks = *self.sticks.get(&number).unwrap_or(&0);
            self.held.insert(number, value & !lost | sticks);
        }
    }

    fn controller(base: u64, id: u64, local_vectors: u64) -> Controller {
        let mut c = Controller::default();
        c.held.insert(msr::BASE, base);
        c.held.insert(msr::ID, id);
        c.held
            .insert(msr::VERSION, 0x15 | (local_vectors - 1) << 16);
        c
    }

    #[test]
    fn the_timer_is_set_to_a_deadline_at_its_vector_and_read_back() {
        let mut c = controller(0xfee0_0000 | ENABLED | 1 << 8, 3, 6);
        assert_eq!(on(&mut c, 3), Ok(()));
        c.writes.clear();
        assert_eq!(timer(&mut c, 0xf1), Ok(()));
        assert_eq!(c.writes, [(0x832, 0x4_00f1), (0x6e0, 0)]);
        // A controller that keeps the timer masked, or does not
        // take the mode, is refused.
        let mut c = controller(0xfee0_0000 | ENABLED | 1 << 8, 3, 6);
        c.sticks.insert(0x832, MASKED);
        assert_eq!(
            timer(&mut c, 0xf1),
            Err(Refused::Local(0x832, MASKED | 0x4_00f1))
        );
        let mut c = controller(0xfee0_0000 | ENABLED | 1 << 8, 3, 6);
        c.lost.insert(0x832, 0b11 << 17);
        assert_eq!(timer(&mut c, 0xf1), Err(Refused::Local(0x832, 0xf1)));
    }

    #[test]
    fn the_controller_is_turned_on_masked_with_its_number_checked() {
        // As a processor leaves reset: on, not in x2APIC mode, six
        // local vectors.
        let mut c = controller(0xfee0_0000 | ENABLED | 1 << 8, 3, 6);
        assert_eq!(on(&mut c, 3), Ok(()));
        assert_eq!(
            c.writes,
            [
                (msr::BASE, 0xfee0_0000 | ENABLED | X2 | 1 << 8),
                (0x832, MASKED),
                (0x835, MASKED),
                (0x836, MASKED),
                (0x837, MASKED),
                (0x834, MASKED),
                (0x833, MASKED),
                (msr::TASK_PRIORITY, 0),
                (msr::SPURIOUS, 0x1ff),
            ]
        );
        // A controller with fewer local vectors is not written where
        // it has none (that would be a fault), one with all seven is
        // masked in all.
        let mut c = controller(ENABLED | X2, 0, 4);
        assert_eq!(on(&mut c, 0), Ok(()));
        let local: Vec<u32> = c
            .writes
            .iter()
            .map(|w| w.0)
            .filter(|n| *n != 0x808 && *n != 0x80f)
            .collect();
        assert_eq!(local, [0x832, 0x835, 0x836, 0x837]);
        let mut c = controller(ENABLED | X2, 0, 7);
        assert_eq!(on(&mut c, 0), Ok(()));
        assert!(c.writes.contains(&(0x82f, MASKED)));
    }

    /// Left in x2APIC mode by the firmware: the base register is not
    /// written at all.
    #[test]
    fn a_controller_already_in_its_mode_is_not_switched_again() {
        let mut c = controller(0xfee0_0000 | ENABLED | X2, 300, 7);
        assert_eq!(on(&mut c, 300), Ok(()));
        assert!(c.writes.iter().all(|w| w.0 != msr::BASE));
    }

    #[test]
    fn a_controller_that_does_not_take_its_values_is_refused() {
        // The mode bit does not stay.
        let mut c = controller(ENABLED, 0, 6);
        c.lost.insert(msr::BASE, X2);
        assert_eq!(on(&mut c, 0), Err(Refused::Mode(ENABLED)));
        assert_eq!(c.writes.len(), 1);
        // Another number than the processor's own: nothing more is
        // written.
        let mut c = controller(ENABLED | X2, 5, 6);
        assert_eq!(on(&mut c, 4), Err(Refused::Number { said: 4, read: 5 }));
        assert!(c.writes.is_empty());
        // The switch does not stay on.
        let mut c = controller(ENABLED | X2, 0, 6);
        c.lost.insert(msr::SPURIOUS, SWITCH);
        assert_eq!(on(&mut c, 0), Err(Refused::Spurious(0xff)));
        // A pin of the processor's own that stays open, or keeps the
        // way it delivers: each of the two, and nothing is switched
        // on after it. What the controller alone sets is let be.
        for (pin, stays) in [(0x835u32, 1u64 << 16), (0x836, 1 << 16)] {
            let mut c = controller(ENABLED, 0, 6);
            c.lost.insert(pin, stays);
            assert_eq!(on(&mut c, 0), Err(Refused::Local(pin, 0)));
            assert!(!c.writes.iter().any(|w| w.0 == msr::SPURIOUS));
        }
        let mut c = controller(ENABLED, 0, 6);
        c.sticks.insert(0x836, 0x400);
        assert_eq!(on(&mut c, 0), Err(Refused::Local(0x836, 0x1_0400)));
        let mut c = controller(ENABLED, 0, 6);
        c.sticks.insert(0x835, 1 << 12 | 1 << 14);
        assert_eq!(on(&mut c, 0), Ok(()));
    }

    #[test]
    fn the_commands_are_the_processors_manuals() {
        assert_eq!(command::init(7), 0x7_0000_c500);
        assert_eq!(command::init_end(7), 0x7_0000_8500);
        assert_eq!(command::start(0x1_0002, 0x9f), 0x1_0002_0000_469f);
        assert_eq!(command::nmi(1), 0x1_0000_4400);
        assert_eq!(command::fixed(2, 0xf0), 0x2_0000_00f0);
    }

    /// What the processor refuses with a fault in this mode: a bit
    /// set where a register has none (quirks register, Q-31b). The
    /// translator in the cloud takes such writes; a processor does
    /// not.
    fn reserved(register: u32) -> u64 {
        match register {
            // The vector, the switch, and the bit that holds back
            // the broadcast of an end.
            msr::SPURIOUS => !0x11ff,
            msr::TASK_PRIORITY => !0xff,
            // Nothing but nought may be written.
            msr::END => !0,
            // The vector, the kind, how and to whom, in the lower
            // half; a number in the upper.
            msr::COMMAND => 0xfff3_3000,
            // The timer has its two mode bits more.
            0x832 => !0x7_10ff,
            // The two pins: kind, polarity and trigger too.
            0x835 | 0x836 => !0x1_a7ff,
            // The error vector has no kind.
            0x837 => !0x1_00ff,
            0x82f | 0x833 | 0x834 => !0x1_07ff,
            _ => 0,
        }
    }

    #[test]
    fn nothing_is_written_where_a_register_has_no_bit() {
        for vectors in [4, 5, 6, 7] {
            let mut c = controller(0xfee0_0000 | ENABLED | 1 << 8, 9, vectors);
            assert_eq!(on(&mut c, 9), Ok(()));
            for (register, value) in &c.writes {
                assert_eq!(value & reserved(*register), 0, "{register:#x} {value:#x}");
            }
            // And none is written that this controller does not
            // have.
            for (register, needs) in msr::LOCAL {
                let written = c.writes.iter().any(|w| w.0 == register);
                assert_eq!(written, vectors > needs, "{register:#x}");
            }
        }
        let none = reserved(msr::COMMAND);
        for id in [0, 1, 7, 255, 256, 0x1_0002, u32::MAX - 1] {
            assert_eq!(command::init(id) & none, 0);
            assert_eq!(command::init_end(id) & none, 0);
            assert_eq!(command::nmi(id) & none, 0);
            for byte in 0..=255 {
                assert_eq!(command::start(id, byte) & none, 0);
                assert_eq!(command::fixed(id, byte) & none, 0);
            }
            // One processor: no shorthand for all of them in any
            // command, and the number is a number, not a set.
            for word in [
                command::init(id),
                command::init_end(id),
                command::start(id, 0x9f),
                command::nmi(id),
                command::fixed(id, 0xf0),
            ] {
                assert_eq!(word & (3 << 18 | 1 << 11), 0);
                assert_eq!(word >> 32, u64::from(id));
            }
        }
    }

    /// What was done to a processor, in order.
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    enum Did {
        Command(u64),
        Wait(u64),
    }

    struct Machine {
        did: Vec<Did>,
        /// The processor answers once this many microseconds have
        /// passed since the first start-up, if ever.
        answers_after: Option<u64>,
        since_start: Option<u64>,
    }

    impl Starter for Machine {
        fn command(&mut self, word: u64) {
            if word & 0x700 == 0x600 && self.since_start.is_none() {
                self.since_start = Some(0);
            }
            self.did.push(Did::Command(word));
        }
        fn wait(&mut self, micros: u64) {
            if let Some(since) = &mut self.since_start {
                *since += micros;
            }
            self.did.push(Did::Wait(micros));
        }
        fn answered(&mut self) -> bool {
            matches!((self.answers_after, self.since_start), (Some(after), Some(since)) if since >= after)
        }
    }

    fn machine(answers_after: Option<u64>) -> Machine {
        Machine {
            did: Vec::new(),
            answers_after,
            since_start: None,
        }
    }

    #[test]
    fn a_processor_is_started_by_reset_and_two_start_ups_and_waited_for() {
        let mut m = machine(Some(1_000));
        assert_eq!(start(&mut m, 2, 0x8000, false), Ok(true));
        let first = [
            Did::Command(command::init(2)),
            Did::Command(command::init_end(2)),
            Did::Wait(10_000),
            Did::Command(command::start(2, 8)),
            Did::Wait(200),
            Did::Command(command::start(2, 8)),
            Did::Wait(200),
        ];
        assert_eq!(m.did[..7], first);
        // It answered 1 ms after the first start-up: six looks of
        // 100 µs after the 400 µs of the two waits, and no more.
        assert_eq!(m.did[7..], [Did::Wait(100); 6]);
    }

    #[test]
    fn a_processor_that_does_not_answer_is_reset_and_left() {
        for (hosted, micros) in [(false, 100_000u64), (true, 5_000_000)] {
            let mut m = machine(None);
            assert_eq!(start(&mut m, 9, 0x1000, hosted), Ok(false));
            let waited: u64 = m.did[7..]
                .iter()
                .map(|d| match d {
                    Did::Wait(micros) => *micros,
                    Did::Command(_) => 0,
                })
                .sum();
            assert_eq!(waited, micros);
            assert_eq!(m.did.last(), Some(&Did::Command(command::init(9))));
            // That reset is the only command after the start-ups.
            let commands = m
                .did
                .iter()
                .filter(|d| matches!(d, Did::Command(_)))
                .count();
            assert_eq!(commands, 5);
            // One that answers just inside its time is taken.
            let mut m = machine(Some(micros + 400));
            assert_eq!(start(&mut m, 9, 0x1000, hosted), Ok(true));
            assert_ne!(m.did.last(), Some(&Did::Command(command::init(9))));
        }
    }

    #[test]
    fn a_processor_that_is_left_out_is_reset_and_nothing_else() {
        let mut m = machine(None);
        park(&mut m, 5);
        assert_eq!(
            m.did,
            [
                Did::Command(command::init(5)),
                Did::Command(command::init_end(5)),
                Did::Wait(AFTER_INIT),
            ]
        );
    }

    #[test]
    fn a_start_page_that_cannot_be_named_sends_nothing() {
        for page in [0u64, 0x10_0000, 0x8001, 0x1_0000_8000] {
            let mut m = machine(Some(0));
            assert_eq!(start(&mut m, 1, page, false), Err(BadPage(page)));
            assert!(m.did.is_empty());
        }
        let mut m = machine(Some(0));
        assert_eq!(start(&mut m, 1, 0xf_f000, false), Ok(true));
        assert_eq!(m.did[3], Did::Command(command::start(1, 0xff)));
    }
}
