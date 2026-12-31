//! The other processors: what the one that boots writes for each to
//! begin on, and what each does to itself when it arrives, before it
//! touches anything of the kernel's (hardware layer design §5c, H4-4
//! and H4-5).
//!
//! A processor that arrives is set up as the boot processor was, in
//! the same order and by the same functions, and compared with it:
//! one that lacks a feature, refuses a register or was left
//! otherwise by the firmware is left out. It says so itself and
//! halts; the others go on without it.

use crate::Platform;
use columen_hal::memory::PAGE;
use columen_hal::ram::Words;
use columen_hal::x86_64::alike::{Likeness, TooMany, Unlike};
use columen_hal::x86_64::extended;
use columen_hal::x86_64::features::{self, control};
use columen_hal::x86_64::start::{self, Start};
use columen_hal::x86_64::{apic, paging, syscall};

/// What a processor that arrives must turn out to be.
#[derive(Clone, Copy, Debug)]
pub struct Expect<'a> {
    /// Its number at its interrupt controller, as the firmware
    /// lists it.
    pub id: u32,
    /// Its page of tables, as the kernel reaches it
    /// ([`crate::Facts::page_of`]).
    pub segments: u64,
    /// Where the processor enters at `SYSCALL`.
    pub calls: syscall::Entries,
    /// The floating-point and vector registers the boot processor
    /// turned on.
    pub extended: extended::State,
    /// What the boot processor holds in the registers the firmware
    /// set.
    pub alike: &'a Likeness,
    /// Where the cores' timers count down ([`crate::Facts::once`]):
    /// the rate the boot processor measured, and the time counter's
    /// own rate. The boot processor's timer cannot be set by a count
    /// of the time counter, and every core's timer is set as its is.
    pub once: Option<(core::num::NonZeroU64, u64)>,
}

/// Why a processor is left out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Left {
    /// It lacks features the kernel needs.
    Features(features::Missing),
    /// Its timer counts down at another rate than the boot
    /// processor's: the last rate it measured, 0 for a measurement
    /// that said nothing.
    Timer(u64),
    /// A control register did not take its value.
    Control(control::Refused),
    /// It has more memory type ranges than are compared.
    Ranges(TooMany),
    /// The firmware left a register otherwise than on the boot
    /// processor.
    Unlike(Unlike),
    /// Its memory type ranges were written as the boot processor's
    /// and are still not those.
    NotGiven(Unlike),
    /// The floating-point and vector registers could not be turned
    /// on.
    Extended(extended::Refused),
    /// They are not the boot processor's: the mask it has.
    OtherRegisters(u64),
    /// The registers of the ways into the kernel did not take their
    /// values.
    Calls(syscall::Refused),
    /// Its interrupt controller is not as set, or says another
    /// number than the firmware lists.
    Controller(apic::Refused),
    /// Its time counter is not in step with the boot processor's:
    /// by how many counts at least the boot processor's is ahead of
    /// it, negative where it is behind ([`Apart`]).
    Counter(i64),
    /// Its time counter could not be set beside the boot
    /// processor's closely enough to say that it is in step: how
    /// far out of step it may be, in counts, or all ones where no
    /// exchange was answered.
    Unsure(u64),
}

impl Left {
    /// The reason as the boot information says it
    /// (`columen_abi::boot::left`).
    #[must_use]
    pub const fn code(&self) -> u8 {
        use columen_abi::boot::left;
        match self {
            Left::Features(_) => left::FEATURES,
            Left::Control(_) => left::CONTROL,
            Left::Ranges(_) => left::RANGES,
            Left::Unlike(_) | Left::Counter(_) | Left::Unsure(_) => left::UNLIKE,
            Left::NotGiven(_) => left::NOT_GIVEN,
            Left::Extended(_) | Left::OtherRegisters(_) => left::EXTENDED,
            Left::Calls(_) => left::CALLS,
            Left::Controller(_) | Left::Timer(_) => left::CONTROLLER,
        }
    }
}

/// How far the boot processor's time counter is from a started
/// processor's, from readings made in turn: the started processor
/// reads its counter, the boot processor then reads its own, and
/// the started processor reads its again. Were the two in step, the
/// boot processor's count would lie between the other two; what it
/// lies outside by is a step no delay explains. Each exchange says
/// that the boot processor's counter is ahead by no less than its
/// count less the later reading and by no more than its count less
/// the earlier; the exchanges together say the narrowest of that.
///
/// The kernel has one time, the highest count any core has told it,
/// and each core's timer is set against its own counter: a core
/// whose counter is ahead ends its waits early in real time by the
/// step and pushes the time on for the others, one that is behind
/// ends them late (review finding C-T-14). A processor out of step
/// by more than a bound is therefore left out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Apart {
    /// The boot processor's counter is ahead by this much at least.
    least: i128,
    /// And by this much at most.
    most: i128,
    /// How many exchanges were made.
    made: u32,
}

impl Default for Apart {
    fn default() -> Self {
        Self::new()
    }
}

impl Apart {
    /// Nothing known yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            least: i128::MIN,
            most: i128::MAX,
            made: 0,
        }
    }

    /// One exchange: the started processor read `before`, then the
    /// boot processor read `theirs`, then the started processor read
    /// `after`.
    pub fn exchange(&mut self, before: u64, theirs: u64, after: u64) {
        let theirs = i128::from(theirs);
        self.least = self.least.max(theirs.saturating_sub(i128::from(after)));
        self.most = self.most.min(theirs.saturating_sub(i128::from(before)));
        self.made = self.made.saturating_add(1);
    }

    /// How many exchanges were made.
    #[must_use]
    pub const fn made(&self) -> u32 {
        self.made
    }

    /// Whether more exchanges would change nothing that matters:
    /// they place the difference within half of `bound`, or show a
    /// step past it. What the exchanges allow only narrows, so a
    /// quiet machine is done after a few and one whose host takes
    /// the processor away goes on to [`STEP_EXCHANGES`].
    #[must_use]
    pub fn enough(&self, bound: u64) -> bool {
        self.known() && (self.within() <= bound / 2 || self.step().unsigned_abs() > bound)
    }

    /// Whether any exchange was made.
    #[must_use]
    pub const fn known(&self) -> bool {
        self.least != i128::MIN
    }

    /// By how many counts the boot processor's counter is ahead at
    /// least, negative where it is behind at least that much, and
    /// nought where the exchanges allow that the two are in step.
    /// Exchanges that contradict each other (a counter that went
    /// back or was written between them) are a step of what they
    /// differ by.
    #[must_use]
    pub fn step(&self) -> i64 {
        let step = if !self.known() {
            0
        } else if self.least > self.most {
            self.least.saturating_sub(self.most)
        } else if self.least > 0 {
            self.least
        } else if self.most < 0 {
            self.most
        } else {
            0
        };
        i64::try_from(step).unwrap_or(if step < 0 { i64::MIN } else { i64::MAX })
    }

    /// Within how many counts the exchanges place the difference: a
    /// step smaller than this is not seen.
    #[must_use]
    pub fn within(&self) -> u64 {
        if !self.known() {
            return u64::MAX;
        }
        u64::try_from(self.most.saturating_sub(self.least)).unwrap_or(0)
    }

    /// How far out of step the exchanges allow the two to be: the
    /// end of what they allow that lies farther from nought. All
    /// ones where there was no exchange.
    #[must_use]
    pub fn may_be(&self) -> u64 {
        if !self.known() {
            return u64::MAX;
        }
        let far = self.least.unsigned_abs().max(self.most.unsigned_abs());
        u64::try_from(far).unwrap_or(u64::MAX)
    }

    /// Whether the processor is in step within `bound` counts: all
    /// that the exchanges allow lies within it. Exchanges that
    /// cannot tell (a host that takes the processor away in each)
    /// do not pass for being in step (review finding C-T-16).
    ///
    /// # Errors
    /// [`Left::Counter`] with a step that is seen and is more than
    /// the bound; [`Left::Unsure`] where none is seen and one more
    /// than the bound may be there, or nothing was exchanged.
    pub fn in_step(&self, bound: u64) -> Result<(), Left> {
        let step = self.step();
        if step.unsigned_abs() > bound {
            return Err(Left::Counter(step));
        }
        let may_be = self.may_be();
        if may_be > bound {
            return Err(Left::Unsure(may_be));
        }
        Ok(())
    }
}

/// The part of a second by which a started processor's time counter
/// may be out of step with the boot processor's and the processor
/// still run: what programs are told ([`columen_abi::COUNTER_STEP_PART`]).
pub const STEP_PART: u64 = columen_abi::COUNTER_STEP_PART;

/// How many exchanges are made with a started processor at most.
pub const STEP_EXCHANGES: u32 = 64;

/// How a processor arrived.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Arrived {
    /// Whether its memory type ranges were not the boot processor's
    /// and were written as that has them.
    pub ranges_given: bool,
    /// What it can do of what programs are told
    /// ([`columen_hal::x86_64::common`]).
    pub can: u64,
    /// Whether its instructions' times tell of their data.
    pub timing: crate::Timing,
}

/// What a processor does to itself when it arrives, on the kernel's
/// own top table and its own stack. Its tables are loaded first, so
/// that a fault in anything after is said.
///
/// # Errors
/// [`Left`]: the caller says why and halts the processor, with
/// nothing of the kernel's touched.
pub fn arrive<P: Platform>(p: &mut P, expect: &Expect<'_>) -> Result<Arrived, Left> {
    p.load_tables(expect.segments, paging::INTERRUPT_TABLE);
    // The timer that is set by a count of the time counter is needed
    // only where the boot processor has it: all cores' timers are
    // set one way.
    let unused: &[features::Feature] = if expect.once.is_some() {
        &features::UNASKED
    } else {
        &[]
    };
    let missing = features::missing(|leaf, subleaf| p.cpuid(leaf, subleaf))
        .without(p.waived())
        .without(unused);
    if !missing.none() {
        return Err(Left::Features(missing));
    }
    // Its own fences, as the boot processor's: a processor on
    // which they do not order has every core read the counter the
    // other way.
    let _ = crate::fenced(p);
    control::apply(p).map_err(Left::Control)?;
    let read = |p: &mut P| {
        Likeness::read(p, |p, leaf, subleaf| p.cpuid(leaf, subleaf)).map_err(Left::Ranges)
    };
    let own = read(p)?;
    let mut ranges_given = false;
    if let Some(unlike) = expect.alike.differs(&own) {
        // Only the memory type ranges can be made alike.
        if !expect.alike.ranges_only(&own) {
            return Err(Left::Unlike(unlike));
        }
        expect
            .alike
            .give(p, |p| p.flush_caches(), |p| p.reload_root());
        // Once, and not again: ranges that do not take are no
        // matter of an emulator's reset.
        if let Some(still) = expect.alike.differs(&read(p)?) {
            return Err(Left::NotGiven(still));
        }
        ranges_given = true;
    }
    let compact = !p.waived().contains(&features::Feature::Xsaves);
    let state = extended::apply(p, |p, leaf, subleaf| p.cpuid(leaf, subleaf), compact)
        .map_err(Left::Extended)?;
    if state != expect.extended {
        return Err(Left::OtherRegisters(state.mask));
    }
    syscall::apply(p, expect.calls, expect.segments).map_err(Left::Calls)?;
    apic::on(p, expect.id).map_err(Left::Controller)?;
    // A timer that counts down counts here as fast as on the boot
    // processor, or this one is left out: one rate sets them all.
    if let Some((rate, hz)) = expect.once {
        if let Err(measured) = crate::once_alike(p, hz, rate).map_err(Left::Controller)? {
            return Err(Left::Timer(measured));
        }
    }
    crate::timer_on(p, expect.once.is_some()).map_err(Left::Controller)?;
    Ok(Arrived {
        ranges_given,
        can: columen_hal::x86_64::common::of(|leaf, subleaf| p.cpuid(leaf, subleaf), state.mask),
        timing: crate::secret_timing(p),
    })
}

/// Write the page a processor begins on: the code, and the words it
/// reads.
///
/// # Errors
/// [`start::Refused`], and nothing written.
pub fn write_start(
    words: &mut impl Words,
    code: &[u8],
    start: &Start,
) -> Result<(), start::Refused> {
    start.check(code)?;
    for at in (0..PAGE).step_by(8) {
        words.store(start.page.wrapping_add(at), start.word(code, at));
    }
    Ok(())
}

/// Leave nothing on the page a processor could begin with: whoever
/// begins there halts (quirks register, Q-3). Nothing is written for
/// an address that is no page's below 1 MiB.
pub fn quiet(words: &mut impl Words, page: u64) {
    if page == 0 || !page.is_multiple_of(PAGE) || page >= 1 << 20 {
        return;
    }
    for at in (0..PAGE).step_by(8) {
        words.store(page.wrapping_add(at), start::QUIET);
    }
}
