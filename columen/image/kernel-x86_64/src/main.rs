//! Columen's kernel image for x86-64.
//!
//! Five things are here and nothing else: the entry point the loader
//! jumps to, the machine as `columen-kernel` wants it, made of the
//! architecture crate's primitives, the leaving for the first
//! program, the function the entry code calls at an exception,
//! interrupt or call, and the panic handler. Each
//! use of `unsafe` is a name the linker or the entry code needs, or
//! a promise about the state the code was entered in; each is a row
//! in `columen/TRUSTED.md`.
#![no_std]
#![no_main]

use columen_abi::boot::left;
use columen_arch_x86_64::entry::Entered;
use columen_arch_x86_64::lock::{Guard, Locked, Stop};
use columen_arch_x86_64::start;
use columen_arch_x86_64::{Core, Direct, Io};
use columen_core::{Fault, Header};
use columen_hal::lock::{Lost, Patience};
#[cfg(feature = "test")]
use columen_hal::uart::Ports;
use columen_hal::uart::{Log, Serial, COM1};
use columen_hal::x86_64::alike::Likeness;
use columen_hal::x86_64::apic;
use columen_hal::x86_64::descriptors::{flag, vector, Early, Frame};
use columen_hal::x86_64::features::control::Registers;
use columen_hal::x86_64::registers;
use columen_hal::x86_64::stopping::{Step, Stopping};
use columen_hal::x86_64::{Cpu, Depart, Setup};
use columen_kernel::call::{self, Went};
use columen_kernel::first::{self, Cell};
#[cfg(feature = "test")]
use columen_kernel::given;
use columen_kernel::others::{self, Expect};
use columen_kernel::trap::{self, trap, Entry, Places, Told, Trapped};
use columen_kernel::{Booted, Facts, Platform};
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// One core's hardware as the kernel proper drives it.
type Hw = columen_hal::x86_64::Machine<Core>;

#[cfg(all(feature = "standard-form", not(feature = "smoke")))]
compile_error!(
    "the standard form of saved extended registers is for a smoke image only: a kernel to run saves in the compacted form"
);

struct Machine {
    core: Core,
}

impl Registers for Machine {
    fn cr0(&self) -> u64 {
        self.core.cr0()
    }
    fn set_cr0(&mut self, value: u64) {
        self.core.set_cr0(value);
    }
    fn cr4(&self) -> u64 {
        self.core.cr4()
    }
    fn set_cr4(&mut self, value: u64) {
        self.core.set_cr4(value);
    }
    fn msr(&self, number: u32) -> u64 {
        self.core.msr(number)
    }
    fn set_msr(&mut self, number: u32, value: u64) {
        self.core.set_msr(number, value);
    }
}

impl columen_hal::x86_64::extended::Extended for Machine {
    fn extended(&self) -> u64 {
        self.core.extended()
    }
    fn set_extended(&mut self, mask: u64) {
        self.core.set_extended(mask);
    }
}

/// The vector a test image has the pins of PCI devices opened to
/// once the IOMMUs are on. No handler is behind it: an interrupt
/// that arrives there stops the kernel, and none is to arrive.
const PIN_VECTOR: u8 = 0x56;

#[cfg(all(feature = "pins", not(feature = "test")))]
compile_error!("`pins` is for test images: the kernel proper opens no pin");

impl Platform for Machine {
    type Words = Direct;
    type Raw = columen_arch_x86_64::Devices;
    fn words(&self) -> Direct {
        self.core.memory()
    }
    fn devices(&mut self) -> columen_arch_x86_64::Devices {
        // SAFETY: the one caller is `columen_kernel::boot`, which
        // gives the value to `Reach::new` with the list it mapped
        // into the device region in the step before, range for
        // range, and looked at there; the mapping is in the kernel's
        // half, which every table this core loads has; and the list
        // is made of the units' registers and configuration space as
        // the firmware's tables name them, which the boot has kept
        // out of all memory.
        unsafe { self.core.devices() }
    }
    fn without_iommu(&self) -> bool {
        cfg!(feature = "no-iommu")
    }
    fn interrupts_on(&self) -> bool {
        self.core.interrupts_on()
    }
    fn direct(&self) -> u64 {
        self.core.direct()
    }
    fn random(&mut self) -> Option<u64> {
        self.core.random()
    }
    fn reload_root(&mut self) {
        self.core.reload_root();
    }
    fn seed(&mut self) -> Option<u64> {
        self.core.seed()
    }
    fn time(&self) -> u64 {
        self.core.time()
    }
    fn spare(&self) -> bool {
        cfg!(feature = "test")
    }
    fn state(&self) -> (u64, u64) {
        (SHARED_PAGES, LOCAL_PAGES)
    }
    fn counter(&mut self) -> u64 {
        self.core.time()
    }
}
impl columen_kernel::x86_64::Platform for Machine {
    fn through_window(&self, at: u64) -> u64 {
        self.core.through_window(at)
    }
    fn entry(&self, vector: u8) -> u64 {
        self.core.entry(vector)
    }
    fn old_controllers(&mut self) -> [u8; 2] {
        columen_hal::x86_64::legacy::quiet(&mut self.core.io())
    }
    fn opened_pins(&self) -> Option<u8> {
        cfg!(feature = "pins").then_some(PIN_VECTOR)
    }
    fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4] {
        let said = self.core.cpuid(leaf, subleaf);
        // An image that makes do with the timer every processor has.
        if cfg!(feature = "smoke-once") && leaf == 1 {
            let [a, b, c, d] = said;
            return [a, b, c & !(1 << 24), d];
        }
        said
    }
    fn load_tables(&mut self, segments: u64, interrupts: u64) {
        self.core.load_tables(segments, interrupts);
    }
    fn calls(&self) -> columen_hal::x86_64::syscall::Entries {
        self.core.calls()
    }
    fn order_otherwise(&mut self) {
        self.core.order_by_rdtscp();
    }
    fn msr_if_there(&self, number: u32) -> Option<u64> {
        self.core.msr_if_there(number)
    }
    fn set_msr_if_taken(
        &mut self,
        which: columen_hal::x86_64::features::Refusable,
        value: u64,
    ) -> bool {
        self.core.set_msr_if_taken(which, value)
    }
    #[cfg(feature = "smoke")]
    fn waived(&self) -> &'static [columen_hal::x86_64::features::Feature] {
        &columen_hal::x86_64::features::SMOKE_WAIVED
    }
    fn power_timer(&mut self, port: u16) -> Option<u32> {
        Some(self.core.io().read_word(port))
    }
    fn flush_caches(&mut self) {
        self.core.flush_caches();
    }
}

/// The port an emulator ends the run on, and the two codes.
#[cfg(feature = "test")]
mod emulator {
    pub const EXIT: u16 = 0xf4;
    pub const BOOTED: u8 = 0x10;
    pub const STOPPED: u8 = 0x11;
}

/// The I/O ports this image keeps: the machine's and, in a test image,
/// which goes on writing after the boot, the port that ends the run
/// and the serial line's, but for that one's last, which the kernel
/// never touches and a program under test does.
fn kept(facts: &columen_kernel::Facts) -> columen_hal::x86_64::ports::Kept {
    #[cfg_attr(not(feature = "test"), allow(unused_mut))]
    let mut ports = facts.ports;
    #[cfg(feature = "test")]
    for (first, count) in [(emulator::EXIT, 4), (COM1, 7)] {
        if let Some(range) = columen_abi::ports::Ports::new(first, count) {
            ports.keep(range);
        }
    }
    ports
}

// A thread runs on the core its time is on, from that core's queue
// of ready threads, and in no other way: the calls that put a thread
// of a caller's choosing on a core are not in this image.
const _: () = assert!(!columen_core::FREE_DISPATCH);

// Only the image that is for it checks its own state.
const _: () = assert!(columen_core::CHECKING == cfg!(feature = "sweep"));

/// The pages the boot is asked for: for what all cores share, and
/// for each core's own state.
const SHARED_PAGES: u64 = if cfg!(feature = "sweep") { 6 } else { 5 };
// One that outgrows its pages is refused as the kernel boots; here it
// does not build.
const _: () =
    assert!(size_of::<Locked<Shared>>() as u64 <= SHARED_PAGES * columen_hal::x86_64::paging::PAGE);
const _: () = assert!(size_of::<Local>() as u64 <= OWN_PAGES * columen_hal::x86_64::paging::PAGE);
const LOCAL_PAGES: u64 = WAKE_PAGES + OWN_PAGES;
/// Of a core's pages, the first are for what it is started with,
/// the rest for its own state.
const WAKE_PAGES: u64 = 2;
const OWN_PAGES: u64 = 2;

/// What all cores share: the kernel, and what the boot made beside
/// it. It lies in pages the boot took for it, and a core reaches it
/// only while it has the kernel's lock.
struct Shared {
    booted: Booted<Direct>,
    /// The first cell, once it is built.
    cell: Option<Cell>,
    /// How often each core found records to answer when it looked,
    /// for a test image to say.
    answered: [u32; 64],
    /// What a test image measures of the lock, since its program
    /// last asked.
    #[cfg(feature = "test")]
    measured: test::Measured,
    /// By the kind of entry ([`KINDS`]): how many, and the sums of
    /// the wait for the lock, the way in, the kernel proper and the
    /// way out.
    #[cfg(feature = "test")]
    kinds: [[u64; 5]; 8],
    /// The most interrupts of one core's timer that a host took back.
    #[cfg(feature = "test")]
    taken_back: u64,
    /// The first interrupt of a timer that came much too early: what
    /// its core had done with the timer (review finding C-T-20).
    #[cfg(feature = "test")]
    hasty: Option<Hasty>,
    /// The most accesses to ports the kernel keeps that programs asked
    /// for on one core.
    #[cfg(feature = "test")]
    kept_asked: u64,
    /// By the trap's number: how many went on to another thread, the
    /// sum of the kernel proper for them, and the least of one.
    #[cfg(feature = "test")]
    traps: [[u64; 3]; 7],
    /// How the calls and the answers of messages were made
    /// ([`WAYS`]).
    #[cfg(feature = "test")]
    ways: [u64; columen_hal::x86_64::WAYS],
    /// How often the state was swept, and how long it took.
    #[cfg(feature = "sweep")]
    sweeps: sweep::Sweeps,
    /// What the cores asked for last.
    #[cfg(feature = "sweep")]
    trail: sweep::Trail,
}

/// One core's own: its hardware, its number, and where the shared
/// state is. It lies in that core's pages; the word above the core's
/// call stack says where, for every entry from a program.
struct Local {
    hw: Hw,
    /// Which core this is, as the firmware lists the processors.
    number: u32,
    /// What the boot found. Nothing changes it.
    facts: Facts,
    shared: &'static Locked<Shared>,
    /// How long this core waits for the lock.
    patience: Patience,
    /// How many calls of this core's programs waited for other
    /// cores, for a test image to say.
    waited: u32,
    /// The longest this core held the kernel's lock for one entry
    /// from a program, in counts of the time counter, for a test
    /// image to say.
    held: u64,
    /// Which entry that was.
    held_by: By,
    /// What the kernel did for that entry up to the end of that
    /// hold: the words it zeroed, and how often the call looked
    /// whether other cores had answered. A long hold with the work
    /// of a short one was not the kernel's.
    #[cfg(feature = "test")]
    held_work: (u64, u32),
    /// The longest hold among the entries for which the kernel
    /// zeroed a whole step or more, and among those for which it
    /// zeroed nothing. The first is the kernel's own longest work;
    /// a second as long as the first says that the time was the
    /// machine's (a hypervisor that gives the guest its memory at
    /// the first touch, or runs something else).
    #[cfg(feature = "test")]
    held_split: (u64, u64),
    /// The shortest hold among the entries for which the kernel
    /// zeroed a whole step or more: its own longest work, with
    /// nothing of the machine's in it (review finding C-B-14).
    #[cfg(feature = "test")]
    step_least: u64,
    /// How many holds were longer than what a run past a budget
    /// costs at most.
    #[cfg(feature = "test")]
    held_over: u32,
    /// The first of those: which entries, for how long, and how
    /// often the kernel read or wrote its memory in each. One with
    /// the work of a short hold was not long by the kernel's doing
    /// (review finding C-B-15). And the count at its end, to look
    /// for what the host did then.
    #[cfg(feature = "test")]
    over: [(By, u64, u64, u64); 6],
    /// The same of the hold with the most such work, how long it was
    /// aside.
    #[cfg(feature = "test")]
    busiest: (By, u64, u64, u64),
    /// The trap and the message header of the entry that zeroed
    /// nothing and held the lock longest.
    #[cfg(feature = "test")]
    held_idle_by: By,
    /// The most words the kernel zeroed for any one entry from the
    /// program, whichever hold was the longest: a `Retype` zeroes a
    /// step a call (kernel spec §3.4a).
    #[cfg(feature = "test")]
    most_zeroed: u64,
    /// The longest a call from the program waited for other cores to
    /// forget what it took away, from when it first let the lock go.
    #[cfg(feature = "test")]
    most_waited: u64,
    /// All such waits together.
    #[cfg(feature = "test")]
    all_waited: u64,
    /// The entries from the program that it made with its flag for
    /// reaching program memory set: calls, faults, interrupts.
    #[cfg(feature = "test")]
    open: [u32; 3],
    /// Where the test image's program goes on after the fault it
    /// said it would make.
    #[cfg(feature = "test")]
    expected: Option<u64>,
    /// The thread the test image's program asked to have started,
    /// by the call being made: done when the call is.
    #[cfg(feature = "test")]
    asked: Option<test::Asked>,
    /// Whether the test image's program asked, by the call being
    /// made, for the IOMMUs' logs to be looked at: done when the
    /// call is.
    #[cfg(feature = "test")]
    looks: bool,
    /// Whether the test image's program asked, by the call being
    /// made, for what was measured: said when the lock is given
    /// back.
    #[cfg(feature = "test")]
    measures: bool,
    /// The line the test image's program said by the call being
    /// made: written when the lock is given back, so that no core
    /// waits for the serial line.
    #[cfg(feature = "test")]
    said: Option<test::Said>,
}

/// The kernel's lock, for the core with this number. The wait is
/// bounded; a core that does not get it stops the machine.
fn take_lock(
    shared: &'static Locked<Shared>,
    number: u32,
    patience: &Patience,
    core: &Core,
) -> Result<Guard<'static, Shared, Halt>, Lost> {
    let mut wait = patience.begin(core.time());
    shared.lock(
        number,
        || {
            core::hint::spin_loop();
            wait.goes_on(core.time())
        },
        Halt(core.io()),
    )
}

impl Local {
    /// A hold of the lock for `held` counts in which the kernel
    /// zeroed `zeroed` words and touched its memory `touched` times,
    /// against the `most` counts a run past a
    /// budget costs.
    #[cfg(feature = "test")]
    fn weigh(&mut self, by: By, (zeroed, touched): (u64, u64), held: u64, most: u64) {
        let ended = self.hw.cpu().time();
        if zeroed >= columen_abi::ZERO_STEP / 8 {
            self.step_least = self.step_least.min(held);
        }
        if touched > self.busiest.2 {
            self.busiest = (by, held, touched, ended);
        }
        if held > most {
            let n = usize::try_from(self.held_over).unwrap_or(usize::MAX);
            if let Some(place) = self.over.get_mut(n) {
                *place = (by, held, touched, ended);
            }
            self.held_over = self.held_over.saturating_add(1);
        }
    }

    /// The kernel's lock, for this core.
    fn lock(&self) -> Result<Guard<'static, Shared, Halt>, Lost> {
        take_lock(self.shared, self.number, &self.patience, self.hw.cpu())
    }

    /// Whether this core may leave the kernel: only without the
    /// lock. Asked on every way out, to a program and to idling
    /// (review of 2509f98): a guard kept somewhere would have every
    /// other core wait out its bound. And the last thing it does
    /// there is to set its timer, right before it goes
    /// ([`columen_hal::x86_64::Machine::leaves`]).
    fn leaves(&mut self) -> bool {
        if self.shared.held_by(self.number) {
            return false;
        }
        // The program may use them; the kernel's timer is still last.
        #[cfg(feature = "sweep")]
        let _ = self.hw.cpu_mut().allow_extended();
        self.hw.leaves();
        true
    }

    /// The serial line, written a line at a time with the line's
    /// turn: the rule for every line of a core that has its state,
    /// whether other cores run yet or not, but the lines of a core
    /// that stops the machine ([`claim_stop`]).
    fn serial(&self) -> Serial<Io> {
        let mut serial = Serial::resume(self.hw.cpu().io(), COM1);
        serial.in_turn(stopping(), self.number);
        serial
    }
}

/// What a processor is started with: one of these for each, in that
/// core's pages, written by the core that boots before it starts
/// the processor and only read afterwards, but for the one word the
/// started processor answers in.
struct Wake {
    /// What the processor has said of itself: nothing (0), that it
    /// arrived, that it runs, or that it is left out.
    said: AtomicU32,
    /// Why it is left out, if it is, as the boot information says
    /// it (`columen_abi::boot::left`), written before it says so.
    why: AtomicU32,
    /// What it can do of what programs are told
    /// (`columen_hal::x86_64::common`), written before it says that it runs.
    can: AtomicU64,
    /// The exchange of time counters (`others::Apart`): the started
    /// processor counts `asks` up, the core that started it writes
    /// its own count into `theirs` and then the same number into
    /// `answers`.
    asks: AtomicU32,
    answers: AtomicU32,
    theirs: AtomicU64,
    /// Its number, as the firmware lists the processors, and its
    /// number at its interrupt controller.
    number: u32,
    id: u32,
    /// How many bytes of physical memory the direct map covers.
    direct: u64,
    /// The kernel's own top table.
    root: u64,
    facts: Facts,
    /// Every processor's number at its interrupt controller.
    ids: [u32; 64],
    count: usize,
    shared: &'static Locked<Shared>,
    patience: Patience,
    /// What the boot processor holds in the registers the firmware
    /// set.
    alike: Likeness,
    /// The pages for its own state.
    own: u64,
}

/// What a core says that stops the machine for a time counter out
/// of step.
/// Why the machine stops when a core finds its time counter written
/// since it started (review finding C-T-17).
const MOVED: &str = "a processor's time counter was written after it started";

const BEHIND: &str =
    "a core's time counter was behind another's by more than the processors' counters may differ";

/// Whether a core's time counter was seen behind another's by more
/// than two cores in step with the boot processor's can differ:
/// every count the kernel is told is read under its lock, so on a
/// machine whose counters are in step none lies below an earlier
/// one. A counter that fell out of step after the processors
/// started (review finding C-T-14) ends waits early or late, and
/// which core it is cannot be told from here: the machine stops.
fn out_of_step<M: columen_core::Mem>(facts: &Facts, kernel: &columen_core::Kernel<M>) -> bool {
    let most = facts.time.map_or(u64::MAX, |(hz, _)| {
        (hz / others::STEP_PART).saturating_mul(2)
    });
    kernel.went_back() > most
}

/// How often a started processor looks for the answer of one
/// exchange of time counters before it gives the comparison up.
const STEP_LOOKS: u32 = 1 << 24;

/// What [`Wake::said`] holds.
mod said {
    pub const ARRIVED: u32 = 1;
    pub const RUNS: u32 = 2;
    pub const LEFT_OUT: u32 = 3;
}

/// The word a core claims to stop the machine, and the cores that
/// are told. Only for a core on a stack of its own: every use is
/// after the boot core's boot or on a started core after it loaded
/// the kernel's top table, or in an entry the entry code found a
/// core for.
fn stopping() -> &'static Stopping {
    // SAFETY: the callers are as said above, and a core has a stack
    // of its own only in the tables whose making also mapped this
    // page (`columen_kernel::own::make`); a started core's table
    // is a copy of their upper half.
    unsafe { columen_arch_x86_64::stopping() }
}

/// Claim the machine's stop for this core before anything is said
/// about one: the other cores that run are sent the interrupt
/// nothing holds back, and halt. Where another core has the stop
/// already, this one halts here with nothing said: one stop is one
/// report. A core that has it may come again.
fn claim_stop(serial: &mut Serial<Io>, core: Option<u32>) {
    // A core that stops the machine waits for no turn: what it had
    // begun goes out, and its report begins on a line of its own.
    serial.out_of_turn();
    // A core that has no number has no stack of its own, and
    // nothing to share a stop with.
    if core.is_none() || stopping().by() == core {
        return;
    }
    let had = stopping().claim_saying(core, |step| match step {
        Step::Had => said_first(serial, core),
        Step::Tell(id) => serial.ports_mut().stop(id),
    });
    if !had {
        loop {
            serial.ports_mut().halt();
        }
    }
}

/// The first line of a core that stops the machine, before it tells
/// the others and says why: if it hangs in either, this much was
/// said.
///
/// The core takes the serial line's turn first and never gives it
/// back, so that a core that is not yet told does not write into
/// what this one says. It waits for the turn as long as a line does
/// and no longer: a core that died with the turn holds nothing up,
/// and the line then may fall into another.
fn said_first(serial: &mut Serial<Io>, core: Option<u32>) {
    if let Some(core) = core {
        let mut looks = 0u32;
        let _ = stopping().speak(core, || {
            core::hint::spin_loop();
            looks = looks.saturating_add(1);
            looks < columen_hal::uart::TURN_LOOKS
        });
    }
    serial.text("\ncolumen: the machine is stopped by core ");
    match core {
        Some(core) => serial.decimal(u64::from(core)),
        None => serial.text("of no number"),
    }
    serial.text("\n");
}

/// The boot core as it starts one other: the commands go to its own
/// interrupt controller, and time is its time counter's.
struct Starting<'a> {
    core: &'a mut Core,
    /// How often the time counter counts in a second.
    hz: u64,
    wake: &'a Wake,
}

impl apic::Starter for Starting<'_> {
    fn command(&mut self, word: u64) {
        self.core.write_msr(apic::msr::COMMAND, word);
    }
    fn wait(&mut self, micros: u64) {
        let counts = self.hz.saturating_mul(micros) / 1_000_000;
        let from = self.core.time();
        while self.core.time().wrapping_sub(from) < counts {
            core::hint::spin_loop();
        }
    }
    fn answered(&mut self) -> bool {
        self.wake.said.load(Ordering::Acquire) != 0
    }
}

/// How a program entered the kernel, for what a test image says of
/// the entry that held the lock longest. Only a test image says it.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "test"), allow(dead_code))]
enum By {
    /// A trap: its number and its message header, as the program
    /// had them.
    Trap(u64, u64),
    /// An exception of the program's, by its vector.
    Fault(u64),
    /// An interrupt while the program ran, by its vector.
    Interrupt(u64),
}

impl By {
    #[cfg(feature = "test")]
    fn say(self, serial: &mut Serial<Io>) {
        match self {
            By::Trap(number, header) => {
                serial.text("trap ");
                serial.hex(number);
                serial.text(" with the message header ");
                serial.hex(header);
            }
            By::Fault(vector) => {
                serial.text("a fault of the program's, vector ");
                serial.hex(vector);
            }
            By::Interrupt(vector) => {
                serial.text("an interrupt, vector ");
                serial.hex(vector);
            }
        }
    }
}

/// The longest holds of [`Local::held_split`] with one more entry:
/// `zeroed` words and `held` counts.
#[cfg(feature = "test")]
fn split((step, nothing): (u64, u64), zeroed: u64, held: u64) -> (u64, u64) {
    if zeroed >= columen_abi::ZERO_STEP / 8 {
        (step.max(held), nothing)
    } else if zeroed == 0 {
        (step, nothing.max(held))
    } else {
        (step, nothing)
    }
}

/// Start every other processor the firmware lists, one after the
/// other, and wait for each to say that it runs or is left out.
/// While one is being started this core writes nothing to the
/// serial line: the line is the started processor's, under the
/// lock. Gives back what all that run can do
/// (`columen_hal::x86_64::common`).
fn start_others(local: &mut Local, serial: &mut Serial<Io>) -> u64 {
    let facts = local.facts;
    let mut common = facts.can;
    // Nothing comes from the old interrupt controllers: their pin
    // is masked at this core's controller, and every line at their
    // own since the boot, after a set-up that puts the one interrupt
    // they can still raise where the kernel knows it.
    if facts.processors <= 1 {
        return common;
    }
    // Why not, if not, the boot said.
    let Some((page, root)) = facts.start else {
        return common;
    };
    let Some((hz, _)) = facts.time else {
        serial.text("columen: no other processor is started: the time counter's rate is not known, and the waits of a start cannot be kept\n");
        return common;
    };
    let alike = match Likeness::read(local.hw.cpu_mut(), |core, leaf, subleaf| {
        core.cpuid(leaf, subleaf)
    }) {
        Ok(alike) => alike,
        Err(many) => {
            let _ = writeln!(
                serial,
                "columen: no other processor is started: {} memory type ranges are more than are compared",
                many.0
            );
            return common;
        }
    };
    let mut ids = [0u32; 64];
    let count = {
        let shared = match local.lock() {
            Ok(shared) => shared,
            Err(why) => {
                let why = lost(serial, why, local.number);
                claim_stop(serial, Some(local.number));
                let _ = writeln!(serial, "columen: STOP {why}");
                stopped(local.hw.cpu_mut(), serial)
            }
        };
        for (to, from) in ids.iter_mut().zip(shared.booted.told.processors) {
            *to = from.apic;
        }
        shared.booted.told.processor_count.min(ids.len())
    };
    // From here on a core that stops the machine tells this one.
    let own_id = usize::try_from(local.number)
        .ok()
        .and_then(|n| ids.get(n))
        .copied();
    if let Some(own_id) = own_id {
        stopping().runs(local.number, own_id);
    }
    let hosted = columen_hal::x86_64::features::hypervisor(|leaf, subleaf| {
        local.hw.cpu().cpuid(leaf, subleaf)
    });
    let code = start::code();
    let mut memory = local.hw.cpu().memory();
    let kernel_root = local.hw.cpu().root();
    let mut running = 1usize;
    // How each went, for the boot information: nothing is said of a
    // processor until it is known.
    let mut went = [left::NOT_STARTED; 64];
    for (number, id) in (0u32..).zip(ids.iter().copied().take(count)) {
        if number == local.number {
            continue;
        }
        let mut note = |how: u8| {
            let place = usize::try_from(number).ok().and_then(|n| went.get_mut(n));
            if let Some(place) = place {
                *place = how;
            }
        };
        let own = u64::from(number)
            .checked_mul(LOCAL_PAGES)
            .and_then(|pages| pages.checked_mul(columen_hal::x86_64::paging::PAGE))
            .and_then(|bytes| facts.locals.checked_add(bytes))
            .filter(|_| facts.locals != 0);
        let after =
            own.and_then(|own| own.checked_add(WAKE_PAGES * columen_hal::x86_64::paging::PAGE));
        let (Some(own), Some(after)) = (own, after) else {
            continue;
        };
        // SAFETY: the pages are that core's own of the ones the
        // boot took for the image (`Platform::state`), the first
        // part of them: free memory given to nothing else and not
        // written before. From here on this core only reads what
        // is there, and the started one is handed the same.
        let wake = unsafe {
            memory.keep(
                own,
                WAKE_PAGES,
                Wake {
                    said: AtomicU32::new(0),
                    why: AtomicU32::new(0),
                    can: AtomicU64::new(0),
                    asks: AtomicU32::new(0),
                    answers: AtomicU32::new(0),
                    theirs: AtomicU64::new(0),
                    number,
                    id,
                    direct: local.hw.cpu().direct(),
                    root: kernel_root,
                    facts,
                    ids,
                    count,
                    shared: local.shared,
                    patience: local.patience,
                    alike,
                    own: after,
                },
            )
        };
        let Some(wake) = wake else {
            claim_stop(serial, Some(local.number));
            serial.text("columen: STOP no place for what a processor is started with\n");
            stopped(local.hw.cpu_mut(), serial)
        };
        let wake: &'static Wake = wake;
        let argument = u64::try_from(core::ptr::from_ref(wake).addr()).unwrap_or(0);
        let stack =
            columen_hal::x86_64::paging::Stacks::of(u64::from(number)).map(|stacks| stacks.enter());
        let Some(stack) = stack else { continue };
        let begin = columen_hal::x86_64::start::Start {
            page,
            root,
            stack,
            entry: start::entry_of(arrived),
            argument,
        };
        if let Err(refused) = others::write_start(&mut memory, code, &begin) {
            let _ = writeln!(
                serial,
                "columen: processor {number} is not started: its page cannot be written: {refused:x?}"
            );
            continue;
        }
        let answered = apic::start(
            &mut Starting {
                core: local.hw.cpu_mut(),
                hz,
                wake,
            },
            id,
            page,
            hosted,
        );
        match answered {
            Ok(true) => {
                // It runs kernel code now, and says how that ended.
                let mut wait = local.patience.begin(local.hw.cpu().time());
                loop {
                    match wake.said.load(Ordering::Acquire) {
                        said::RUNS => {
                            running = running.saturating_add(1);
                            common &= wake.can.load(Ordering::Acquire);
                            note(left::RUNS);
                            break;
                        }
                        said::LEFT_OUT => {
                            let why = wake.why.load(Ordering::Acquire);
                            note(u8::try_from(why).unwrap_or(left::NO_PLACE));
                            // It said why and halted. Reset, it
                            // waits for a start-up nobody sends,
                            // with nothing of the kernel's loaded.
                            apic::park(
                                &mut Starting {
                                    core: local.hw.cpu_mut(),
                                    hz,
                                    wake,
                                },
                                id,
                            );
                            break;
                        }
                        _ => {}
                    }
                    // It asks what this core's time counter says,
                    // to set its own beside it.
                    let asked = wake.asks.load(Ordering::Acquire);
                    // Relaxed: only this core writes that word.
                    if asked != wake.answers.load(Ordering::Relaxed) {
                        wake.theirs.store(local.hw.cpu().time(), Ordering::Release);
                        wake.answers.store(asked, Ordering::Release);
                    }
                    if !wait.goes_on(local.hw.cpu().time()) {
                        claim_stop(serial, Some(local.number));
                        serial.text("columen: STOP processor ");
                        serial.decimal(u64::from(number));
                        serial.text(" arrived in the kernel and said no more\n");
                        stopped(local.hw.cpu_mut(), serial)
                    }
                    core::hint::spin_loop();
                }
            }
            Ok(false) => {
                note(left::NO_ANSWER);
                let _ = writeln!(
                    serial,
                    "columen: processor {number} (number {id:#x} at its interrupt controller) did not answer and is left out"
                );
            }
            Err(bad) => {
                let _ = writeln!(
                    serial,
                    "columen: processor {number} is not started: no start can name the page at {:#x}",
                    bad.0
                );
            }
        }
    }
    // Whoever begins on the page from now on halts there.
    others::quiet(&mut memory, page);
    // What the first cell is told of each.
    match local.lock() {
        Ok(mut shared) => {
            let told = &mut shared.booted.told;
            for (number, (to, how)) in told.processors.iter_mut().zip(went).enumerate() {
                if number < count && u32::try_from(number).ok() != Some(local.number) {
                    to.left = how;
                }
            }
        }
        Err(why) => {
            let why = lost(serial, why, local.number);
            let _ = writeln!(serial, "columen: STOP {why}");
            stopped(local.hw.cpu_mut(), serial)
        }
    }
    let _ = writeln!(
        serial,
        "columen: {running} of {count} processors run; processors that share a core are started like any other"
    );
    common
}

/// Has the core watch the register for its time counter's
/// adjustment, where the processor says it has one (CPUID leaf 7,
/// EBX bit 1): a write of the counter is then seen by the core
/// itself at its next entry (review finding C-T-17).
///
/// Not under a hypervisor: there nothing but the guest's own kernel
/// writes that register, and a read of it leaves the guest (1.8 µs
/// an entry under KVM). The smoke images that write the counter
/// forward watch all the same, to show the stop.
// The register no processor has is among those this kernel may write
// in a test image and in no other (review finding C-K-3).
const _: () = assert!(columen_hal::x86_64::features::REFUSABLE_TEST == cfg!(feature = "test"));

fn watch(hw: &mut Hw) -> Watch {
    let [_, has, ..] = hw.cpu().cpuid(7, 0);
    let hosted =
        columen_hal::x86_64::features::hypervisor(|leaf, subleaf| hw.cpu().cpuid(leaf, subleaf));
    let forced = cfg!(any(
        feature = "smoke-forward",
        feature = "smoke-forward-adjust"
    ));
    if has & (1 << 1) == 0 {
        Watch::NoRegister
    } else if hosted && !forced {
        Watch::Hosted
    } else {
        hw.watch_counter();
        Watch::Watched
    }
}

/// Whether a core watches the register for its counter's adjustment
/// ([`watch`]), and why not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Watch {
    Watched,
    /// The processor says it runs under a hypervisor.
    Hosted,
    /// The processor has no such register.
    NoRegister,
}

/// A started core's own state, made in its own pages.
///
/// Not part of [`arrived`]: what is built here on the way to those
/// pages is as large as a frame may be, and that function's frame is
/// a started core's first.
#[inline(never)]
fn own(core: Core, wake: &'static Wake) -> Option<&'static mut Local> {
    let facts = wake.facts;
    let (units, functions, watches, interrupts) =
        columen_kernel::iommu::driven(facts.started.as_ref());
    let setup = Setup {
        core: wake.number,
        cores: wake.ids.get(..wake.count).unwrap_or(&[]),
        kernel_root: wake.root,
        mask: facts.extended.mask,
        fresh: facts.first_state,
        saved_word: facts.extended.saved_word(),
        barrier: facts.barrier,
        units,
        functions,
        watches,
        interrupts,
        once: facts.once,
        least: facts.least,
        ports: kept(&facts),
    };
    let memory = core.memory();
    Hw::new(core, &setup).and_then(|mut hw| {
        let _ = watch(&mut hw);
        // SAFETY: the pages are the rest of this core's own of the
        // ones the boot took for the image: free memory given to
        // nothing else, and no other core is told of them.
        unsafe {
            memory.keep(
                wake.own,
                OWN_PAGES,
                Local {
                    hw,
                    number: wake.number,
                    facts,
                    shared: wake.shared,
                    patience: wake.patience,
                    waited: 0,
                    held: 0,
                    held_by: By::Trap(0, 0),
                    #[cfg(feature = "test")]
                    held_work: (0, 0),
                    #[cfg(feature = "test")]
                    held_split: (0, 0),
                    #[cfg(feature = "test")]
                    step_least: u64::MAX,
                    #[cfg(feature = "test")]
                    held_over: 0,
                    #[cfg(feature = "test")]
                    over: [(By::Trap(0, 0), 0, 0, 0); 6],
                    #[cfg(feature = "test")]
                    busiest: (By::Trap(0, 0), 0, 0, 0),
                    #[cfg(feature = "test")]
                    held_idle_by: By::Trap(0, 0),
                    #[cfg(feature = "test")]
                    most_zeroed: 0,
                    #[cfg(feature = "test")]
                    most_waited: 0,
                    #[cfg(feature = "test")]
                    all_waited: 0,
                    #[cfg(feature = "test")]
                    open: [0; 3],
                    #[cfg(feature = "test")]
                    expected: None,
                    #[cfg(feature = "test")]
                    asked: None,
                    #[cfg(feature = "test")]
                    looks: false,
                    #[cfg(feature = "test")]
                    measures: false,
                    #[cfg(feature = "test")]
                    said: None,
                },
            )
        }
    })
}

/// Where a started processor goes on: on its own stack, on the
/// table made for its start, with the address of its [`Wake`].
extern "sysv64" fn arrived(handed: u64) -> ! {
    // SAFETY: this function is entered only by the start code
    // (`columen_arch_x86_64::start`), with the word the boot core
    // wrote into the start page for this processor: the address of
    // the `Wake` it put in this core's pages with `Direct::keep`,
    // which the start table maps as the kernel's own does.
    let Some(wake) = (unsafe { start::handed::<Wake>(handed) }) else {
        // Nothing to say and nothing to say it with. The core that
        // started this one gets no answer and resets it.
        loop {
            core::hint::spin_loop();
        }
    };
    wake.said.store(said::ARRIVED, Ordering::Release);
    // SAFETY: the start code's state: ring 0, 64-bit mode,
    // interrupts off, on this core, for which nothing else made a
    // `Core`. The kernel's half of the loaded table is the boot
    // core's, the direct map in it; the writers through it are the
    // ones named at `_start`.
    let mut core = unsafe { Core::take(wake.direct) };
    // SAFETY: the table is the one the boot core runs on, read from
    // its register; the start table's upper half is a copy of its,
    // so the image, this stack and the direct map are where they
    // are now.
    unsafe { core.load_root(wake.root) };
    let facts = wake.facts;
    let mut machine = Machine { core };
    let arrived = facts.page_of(wake.number).map(|segments| {
        others::arrive(
            &mut machine,
            &Expect {
                id: wake.id,
                segments,
                calls: facts.calls,
                extended: facts.extended,
                alike: &wake.alike,
                once: facts.once.zip(facts.time.map(|time| time.0)),
            },
        )
    });
    // A smoke image has the third processor read its time counter
    // a hundredth of a second ahead of what it says, to show what
    // becomes of a processor that is out of step, and of one that
    // is left out: it says so, is reset, and the first program is
    // told.
    #[cfg(feature = "smoke-left")]
    let shift = if wake.number == 2 {
        facts.time.map_or(1 << 24, |(hz, _)| hz / 100)
    } else {
        0
    };
    #[cfg(not(feature = "smoke-left"))]
    let shift = 0u64;
    // Its time counter beside the boot processor's, which waits for
    // this one and answers: out of step by more than a 65536th of
    // a second it is left out (review finding C-T-14).
    let mut apart = others::Apart::new();
    let arrived = match arrived {
        Some(Ok(arrived)) => {
            let bound = facts
                .time
                .map_or(u64::MAX, |(hz, _)| hz / others::STEP_PART);
            'exchanges: for ask in 1..=others::STEP_EXCHANGES {
                let before = machine.core.time().wrapping_add(shift);
                wake.asks.store(ask, Ordering::Release);
                let mut looks = 0u32;
                while wake.answers.load(Ordering::Acquire) != ask {
                    looks = looks.saturating_add(1);
                    if looks > STEP_LOOKS {
                        break 'exchanges;
                    }
                    core::hint::spin_loop();
                }
                let theirs = wake.theirs.load(Ordering::Acquire);
                apart.exchange(before, theirs, machine.core.time().wrapping_add(shift));
                if apart.enough(bound) {
                    break;
                }
            }
            Some(apart.in_step(bound).map(|()| arrived))
        }
        other => other,
    };
    let mut serial = Serial::resume(machine.core.io(), COM1);
    // The line is this processor's while it starts: the core that
    // started it waits, and writes nothing.
    let lock = |core: &Core| take_lock(wake.shared, wake.number, &wake.patience, core);
    let arrived = match arrived {
        Some(Ok(arrived)) => arrived,
        left => {
            if let Ok(shared) = lock(&machine.core) {
                let _ = writeln!(
                    serial,
                    "columen: processor {} is left out: {left:x?}",
                    wake.number
                );
                drop(shared);
            }
            let why = match left {
                Some(Err(why)) => why.code(),
                _ => left::NO_PLACE,
            };
            wake.why.store(u32::from(why), Ordering::Release);
            wake.said.store(said::LEFT_OUT, Ordering::Release);
            loop {
                machine.core.halt();
            }
        }
    };
    let local = own(machine.core, wake);
    let Some(local) = local else {
        claim_stop(&mut serial, Some(wake.number));
        serial.text("columen: STOP no machine or no place for a started processor\n");
        spin(&mut serial)
    };
    // From here on this core's lines go out whole, with the line's
    // turn.
    serial.in_turn(stopping(), local.number);
    // The first thing a core does with the kernel.
    let started = match local.lock() {
        Ok(mut shared) => {
            // And the second: it looks at its queue of ready threads,
            // finds nothing there, and sets its idle word. From then
            // on a core that makes a thread ready for this one wakes
            // it; without the word nobody would.
            let k = &mut shared.booted.kernel;
            let started = k
                .start_core(local.number)
                .and_then(|()| k.look_again(local.number, &mut local.hw))
                .and_then(|_| k.is_idle(local.number))
                .and_then(|idle| idle.then_some(()).ok_or(columen_core::Fault::BadAddress(0)));
            if started.is_ok() {
                serial.text("columen: processor ");
                serial.decimal(u64::from(local.number));
                let step = apart.step();
                if step == 0 {
                    serial.text("'s time counter is in step with the boot processor's, as far as ");
                    serial.decimal(apart.may_be());
                    serial.text(" counts say after ");
                    serial.decimal(u64::from(apart.made()));
                    serial.text(" exchanges\n");
                } else {
                    serial.text("'s time counter is out of step: the boot processor's is ");
                    serial.text(if step > 0 { "ahead" } else { "behind" });
                    serial.text(" by ");
                    serial.decimal(step.unsigned_abs());
                    serial.text(" counts at least, and by ");
                    serial.decimal(apart.may_be());
                    serial.text(" at most, after ");
                    serial.decimal(u64::from(apart.made()));
                    serial.text(" exchanges\n");
                }
                let [_, has, ..] = local.hw.cpu().cpuid(7, 0);
                if has & (1 << 1) == 0 {
                    serial.text("columen: processor ");
                    serial.decimal(u64::from(local.number));
                    serial.text(" has no register for its time counter's adjustment: a write of its counter is not watched for\n");
                }
                serial.text("columen: processor ");
                serial.decimal(u64::from(local.number));
                serial.text(" runs, number ");
                serial.hex(u64::from(wake.id));
                serial.text(" at its interrupt controller");
                if arrived.ranges_given {
                    serial.text("; its memory type ranges were not the boot processor's and were written as those");
                }
                if arrived.timing == columen_kernel::Timing::Refused {
                    serial.text("; it did not take the setting that keeps secrets out of its instructions' times");
                }
                serial.text("\n");
            }
            started.is_ok()
        }
        Err(why) => {
            let why = lost(&mut serial, why, local.number);
            claim_stop(&mut serial, Some(local.number));
            let _ = writeln!(serial, "columen: STOP {why}");
            false
        }
    };
    if !started {
        claim_stop(&mut serial, Some(local.number));
        serial.text("columen: STOP a started processor could not start with the kernel\n");
        stopped(local.hw.cpu_mut(), &mut serial)
    }
    // Its interrupt table has been loaded since it arrived: from
    // here on a core that stops the machine tells this one. One
    // that stopped it before was not told, so this core looks.
    stopping().runs(wake.number, wake.id);
    if stopping().claimed() {
        loop {
            serial.ports_mut().halt();
        }
    }
    // A smoke image has the second processor say that it lacks the
    // instructions for AES, to show that no program is told of what
    // one processor cannot do.
    #[cfg(feature = "smoke-left")]
    let can = if wake.number == 1 {
        arrived.can & !columen_abi::x86_64::Can::Aes.bit()
    } else {
        arrived.can
    };
    #[cfg(not(feature = "smoke-left"))]
    let can = arrived.can;
    wake.can.store(can, Ordering::Release);
    wake.said.store(said::RUNS, Ordering::Release);
    // Nothing has been asked of this core yet, and the boot core
    // may hold the lock for long while it builds the first cell: so
    // the core halts until it is asked, and takes the lock only then
    // (the review's point on 91f1795). A smoke image whose first
    // started core stops the machine has it go on at once.
    #[cfg(not(any(feature = "smoke-stop", feature = "smoke-stuck")))]
    local.hw.cpu_mut().idle();
    waiting(local, &mut serial)
}

/// A core with nothing to run: it answers what the others ask of
/// it, runs the thread at the head of its queue of ready threads
/// when there is one, and halts until it is asked or woken again.
/// Interrupts are on only while it is halted.
fn waiting(local: &mut Local, serial: &mut Serial<Io>) -> ! {
    // A smoke image has the first started core stop the machine as
    // soon as it runs, and wait before it leaves the emulator: a
    // boot core that was not halted by then has gone on, and says
    // so by every line it writes.
    #[cfg(feature = "smoke-stop")]
    if local.number == 1 {
        claim_stop(serial, Some(local.number));
        serial.text(
            "columen: STOP a smoke image stops the machine from core 1
",
        );
        let counts = local.facts.time.map_or(0, |(hz, _)| hz.saturating_mul(2));
        let from = local.hw.cpu().time();
        while local.hw.cpu().time().wrapping_sub(from) < counts {
            core::hint::spin_loop();
        }
        stopped(local.hw.cpu_mut(), serial)
    }
    // A smoke image has the first started core run its stack over
    // as soon as it runs: a started core's stack ends at a page that
    // is not mapped as the boot core's does, and its double fault
    // has a stack of its own.
    #[cfg(feature = "smoke-overflow-other")]
    if local.number == 1 {
        serial.text("columen: TEST next, a started core's stack that runs over\n");
        let depth = sink(0);
        serial.text("columen: TEST FAILED the stack had no end, ");
        serial.decimal(depth);
        serial.text("\n");
    }
    // A smoke image has the first started core set its time counter
    // back by a hundredth of a second as soon as it runs: the next
    // count it tells the kernel lies below one told before, and the
    // machine must stop.
    #[cfg(feature = "smoke-back")]
    if local.number == 1 {
        let back = local.facts.time.map_or(1 << 24, |(hz, _)| hz / 100);
        let now = local.hw.cpu().time();
        columen_hal::x86_64::features::control::Registers::set_msr(
            local.hw.cpu_mut(),
            0x10,
            now.saturating_sub(back),
        );
        // The write shows in the register this core watches, and
        // the core would see it itself. This image is for the other
        // check, the one a core makes of another's count, so the
        // core takes the register as it is now.
        if local.hw.counter_watched() {
            local.hw.watch_counter();
        }
    }
    // Two smoke images have it set forward by as much, one through
    // the counter and one through the register for its adjustment:
    // the core must see it at its next entry, before it tells the
    // kernel a time that ends waits early, and stop the machine.
    #[cfg(feature = "smoke-forward")]
    if local.number == 1 {
        let on = local.facts.time.map_or(1 << 24, |(hz, _)| hz / 100);
        let now = local.hw.cpu().time();
        columen_hal::x86_64::features::control::Registers::set_msr(
            local.hw.cpu_mut(),
            0x10,
            now.saturating_add(on),
        );
    }
    #[cfg(feature = "smoke-forward-adjust")]
    if local.number == 1 {
        use columen_hal::x86_64::features::control::Registers;
        let on = local.facts.time.map_or(1 << 24, |(hz, _)| hz / 100);
        let had = Registers::msr(local.hw.cpu(), columen_hal::x86_64::COUNTER_ADJUST);
        Registers::set_msr(
            local.hw.cpu_mut(),
            columen_hal::x86_64::COUNTER_ADJUST,
            had.wrapping_add(on),
        );
    }
    // A smoke image has the last processor of three take the
    // kernel's lock and keep it: the boot core, which comes for it
    // next, gives up after its wait and says who had it.
    #[cfg(feature = "smoke-stuck")]
    if local.number == 2 {
        if let Ok(shared) = local.lock() {
            core::mem::forget(shared);
        }
        loop {
            core::hint::spin_loop();
        }
    }
    /// What a core that ran nothing does after it looked.
    enum Next {
        Runs(Header),
        Looks,
        Halts,
    }
    loop {
        let mut again = false;
        let mut stray = false;
        let why = match local.lock() {
            Ok(mut shared) => {
                // A smoke image has the started cores answer nothing,
                // to show that a call then gives up and stops.
                // What the core took of devices' interrupts where it
                // waited: the interrupt controller has each in
                // service until it is told, so it is the list. The
                // kernel is told of each, highest first, and then the
                // controller, which may let the next one in only
                // when the core waits again.
                //
                // Before them, the core's own timer, whose vector is
                // above every device's: the kernel is told the time,
                // looks at the deadlines the core keeps, and the
                // controller is told.
                // Whether it fired is asked before the time is read:
                // one that fires between the two is not early.
                let fired = local.hw.timer_fired();
                // A counter that was written is not the time: the
                // kernel is told nothing new, so no wait ends by
                // it, and the machine stops below.
                let moved = !local.hw.counter_stands();
                let now = if moved {
                    shared.booted.kernel.now()
                } else {
                    local.hw.time()
                };
                shared.booted.kernel.advance(now);
                let timed = if fired {
                    let ended = shared.booted.kernel.expire(local.number, &mut local.hw);
                    local.hw.handled();
                    // What it cost is counted for the core, as where
                    // a program was interrupted.
                    let spent = local.hw.time().saturating_sub(now);
                    ended.and_then(|_| {
                        shared
                            .booted
                            .kernel
                            .interrupt_cost(local.number, None, spent)
                    })
                } else {
                    Ok(())
                };
                #[cfg(feature = "sweep")]
                local.hw.cpu_mut().forbid_extended();
                let (arrived, strayed) = devices(local, &mut shared);
                let arrived = timed.and(arrived);
                stray = strayed;
                let served = if cfg!(feature = "smoke-deaf") && local.number != local.facts.core {
                    arrived.map(|()| (false, false))
                } else {
                    arrived.and_then(|()| {
                        shared
                            .booted
                            .kernel
                            .serve_saying(local.number, &mut local.hw)
                    })
                };
                if matches!(served, Ok((true, _))) {
                    let place = usize::try_from(local.number)
                        .ok()
                        .and_then(|n| shared.answered.get_mut(n));
                    if let Some(count) = place {
                        *count = count.saturating_add(1);
                    }
                }
                // What the core does next: it leaves for the thread
                // it took from its queue of ready threads; or it
                // looks at the queue again, when one look stopped as
                // many threads as one look may; or, with its idle
                // word set under this lock, it halts until a core
                // that has something for it wakes it. The word is
                // set before the queue is looked at for the last
                // time, and interrupts are off from there to the
                // halt: no wake-up is lost between the two.
                //
                // Whatever woke the core, it sets its timer for the
                // earliest deadline it keeps before it leaves or
                // halts: another core may have given it one.
                let k = &mut shared.booted.kernel;
                let next = served.and_then(|_| {
                    k.retimed(local.number, &mut local.hw)?;
                    Ok(match k.thread_on(local.number)? {
                        Some(thread) => Next::Runs(thread),
                        None if k.is_idle(local.number)? => Next::Halts,
                        None => {
                            k.look_again(local.number, &mut local.hw)?;
                            Next::Looks
                        }
                    })
                });
                let frame = match next {
                    Ok(Next::Runs(thread)) => {
                        Some(leave_for(&mut local.hw, &shared.booted, thread))
                    }
                    _ => None,
                };
                let behind = out_of_step(&local.facts, &shared.booted.kernel);
                drop(shared);
                match frame {
                    Some(Ok(_)) if behind || moved => {}
                    Some(Ok(frame)) if local.leaves() && local.hw.broken().is_none() => {
                        #[cfg(feature = "turns")]
                        {
                            serial.text("columen: TEST core ");
                            serial.decimal(u64::from(local.number));
                            serial.text(" runs a thread from its queue\n");
                        }
                        leave(local, serial, &frame)
                    }
                    Some(Ok(_)) | None => {}
                    Some(Err(why)) => {
                        claim_stop(serial, Some(local.number));
                        serial.text("columen: STOP ");
                        serial.text(why);
                        serial.text("\n");
                        stopped(local.hw.cpu_mut(), serial)
                    }
                }
                again = matches!(next, Ok(Next::Looks));
                match (next, local.hw.broken()) {
                    _ if moved => Some(MOVED),
                    _ if behind => Some(BEHIND),
                    (Ok(_), None) => None,
                    (Err(_), _) => Some("the kernel found its own memory wrong"),
                    (_, Some(_)) => Some("the machine did what it must not"),
                }
            }
            Err(why) => Some(lost(serial, why, local.number)),
        };
        let why = match why {
            _ if stray => Some("an interrupt the kernel did not ask for, where a core waits"),
            None if local.leaves() => None,
            None => Some(HELD),
            why => why,
        };
        if let Some(why) = why {
            claim_stop(serial, Some(local.number));
            serial.text("columen: STOP ");
            serial.text(why);
            serial.text(", on core ");
            serial.decimal(u64::from(local.number));
            serial.text("\n");
            stopped(local.hw.cpu_mut(), serial)
        }
        if !again {
            // What the core took of a device before it came here has
            // been handled by now, or the interrupt controller holds
            // back every interrupt of a handler from this core for
            // good and whoever waits for one waits without end
            // (review finding C-H5-36): that is said, not waited out.
            if local.hw.in_service().is_some() {
                claim_stop(serial, Some(local.number));
                serial.text("columen: STOP an interrupt was taken and never handled, on core ");
                serial.decimal(u64::from(local.number));
                serial.text("\n");
                stopped(local.hw.cpu_mut(), serial)
            }
            local.hw.cpu_mut().idle();
        }
    }
}

/// What the core took of devices' interrupts where it waited: the
/// kernel is told of each, and then the interrupt controller. Whether
/// the kernel found its memory as it must be, and whether an
/// interrupt was there that a kernel which delivers none had not
/// asked for.
///
/// Not part of the function that waits: that one's frame is a
/// started core's first.
#[inline(never)]
fn devices(local: &mut Local, shared: &mut Shared) -> (Result<(), columen_core::Fault>, bool) {
    let mut since = local.hw.cpu().time();
    for _ in 0..=columen_hal::x86_64::HANDLER_VECTORS {
        let Some(vector) = local.hw.in_service() else {
            break;
        };
        // On a machine where no device's interrupt is delivered, one
        // that arrives was asked for by nothing.
        if !call::asked_for(&shared.booted.kernel, vector) {
            return (Ok(()), true);
        }
        // (What a call spent on entries before is not this hold's.)
        #[cfg(feature = "test")]
        let asked = {
            let _ = local.hw.told();
            local.hw.cpu().time()
        };
        let k = &mut shared.booted.kernel;
        let arrived = call::outside(k, &mut local.hw, local.number, vector);
        #[cfg(feature = "test")]
        let answered = local.hw.cpu().time();
        local.hw.handled();
        let now = local.hw.cpu().time();
        #[cfg(feature = "test")]
        {
            shared.measured.held.add(now.wrapping_sub(since));
            shared.measured.before.add(asked.wrapping_sub(since));
            shared.measured.inside.add(answered.wrapping_sub(asked));
            let [set, forgot] = local.hw.told();
            shared.measured.set.add(set);
            shared.measured.forgot.add(forgot);
        }
        // What it cost is counted for the core and for the handler.
        let counted = shared.booted.kernel.interrupt_cost(
            local.number,
            arrived.as_ref().ok().copied().flatten(),
            now.saturating_sub(since),
        );
        since = now;
        if let Err(fault) = arrived.map(|_| ()).and(counted) {
            return (Err(fault), false);
        }
    }
    (Ok(()), false)
}

/// What a core does when the lock does not take back what it gave.
struct Halt(Io);

impl Stop for Halt {
    fn stop(self, core: u32) -> ! {
        let mut serial = Serial::resume(self.0, COM1);
        claim_stop(&mut serial, Some(core));
        serial.text("columen: STOP the kernel's lock did not take back what core ");
        serial.decimal(u64::from(core));
        serial.text(" gave: its words were written over\n");
        #[cfg(feature = "test")]
        serial.ports_mut().write(emulator::EXIT, emulator::STOPPED);
        loop {
            serial.ports_mut().halt();
        }
    }
}

/// The ways [`Shared::ways`] counts: a call and an answer by the
/// short path, and why the general path was asked instead, in the
/// order of `columen_core::NotShort`. Most of those that are not its
/// message, or name no endpoint, are calls of the kernel's own.
#[cfg(feature = "test")]
const WAYS: [&str; columen_hal::x86_64::WAYS] = [
    "a call",
    "an answer",
    "no: the core",
    "no: the message",
    "no: the name",
    "no: the other thread",
    "no: the time",
    "no: one before it",
    "no: memory taken back",
    "no: the kernel's own",
];

/// The kinds of entry [`Shared::kinds`] counts apart: a trap, the
/// core's timer, another core's asking and the rest, each by whether
/// the core goes back to the thread it came from.
#[cfg(feature = "test")]
const KINDS: [&str; 8] = [
    "trap, same thread",
    "trap, another",
    "timer, same thread",
    "timer, another",
    "asked, same thread",
    "asked, another",
    "other, same thread",
    "other, another",
];

/// The line when a core would leave the kernel with its lock.
const HELD: &str = "the core would leave the kernel with the kernel's lock held";

/// Why the lock was not had, for the line that stops the machine;
/// who waited and who had it is said here. The stop is claimed
/// first.
fn lost(serial: &mut Serial<Io>, lost: Lost, core: u32) -> &'static str {
    // It writes a line of its own, and only on the way to a stop.
    claim_stop(serial, Some(core));
    match lost {
        Lost::Again => "this core has the kernel's lock and came for it again",
        Lost::Unnamed => "a core with no number came for the kernel's lock",
        Lost::Stuck(stuck) => {
            serial.text("columen: the kernel's lock: number ");
            serial.decimal(u64::from(stuck.waited));
            serial.text(" waited while number ");
            serial.decimal(u64::from(stuck.serving));
            serial.text(" had it, on core ");
            match stuck.holder {
                Some(core) => serial.decimal(u64::from(core)),
                None => serial.text("none"),
            }
            serial.text("\n");
            "the wait for the kernel's lock was given up"
        }
    }
}

/// Nothing can go on, and there is no core to halt with.
fn spin(serial: &mut Serial<Io>) -> ! {
    #[cfg(feature = "test")]
    serial.ports_mut().write(emulator::EXIT, emulator::STOPPED);
    let _ = serial;
    loop {
        core::hint::spin_loop();
    }
}

/// Where the loader jumps: the address of what it hands over, and
/// how many bytes of physical memory it mapped.
// SAFETY: the name is the one the linker script names as the entry,
// and no other symbol of the image has it.
#[unsafe(no_mangle)]
pub extern "sysv64" fn _start(handover: u64, direct: u64) -> ! {
    // SAFETY: the loader's contract (`columen_arch_x86_64::enter`,
    // and the tables `columen_hal::x86_64::paging` makes): ring 0, 64-bit
    // mode, interrupts off, this the only core running, `direct`
    // bytes of physical memory mapped at the direct map's address.
    // The writers through the direct map are `columen-kernel`,
    // which writes through `Ram`, to the loaded top table's lower
    // half, and to the stacks and tables it takes for itself before
    // `Ram` is made, and the hardware layer's machine, which writes
    // into thread objects that lie in `Ram`'s memory.
    let core = unsafe { Core::take(direct) };
    let mut serial = Serial::start(core.io(), COM1);
    let mut machine = Machine { core };
    // Until the boot has made the kernel's own tables, a fault is
    // taken through these: said, and the machine stops. They are on
    // this function's stack, which is the loader's and stays mapped,
    // and this function never returns, so they are there for as long
    // as the processor is told of them.
    let mut early = Early::empty();
    let at = u64::try_from(core::ptr::from_mut(&mut early).addr()).unwrap_or(1);
    match early.fill(at, |vector| machine.core.entry(vector)) {
        Some((segments, interrupts)) => machine.core.load_tables(segments, interrupts),
        None => {
            let _ = writeln!(serial, "columen: STOP no place for the first tables");
            loop {
                machine.core.halt();
            }
        }
    }
    #[cfg(feature = "smoke-early")]
    {
        let _ = writeln!(
            serial,
            "columen: TEST next, an instruction that is none, early"
        );
        machine.core.undefined();
        let _ = writeln!(serial, "columen: TEST FAILED the kernel went on after it");
    }
    // The words the image script looks for: in a test image, in a
    // smoke image, and in no other.
    #[cfg(feature = "test")]
    let _ = writeln!(serial, "columen: TEST IMAGE, never a kernel to run");
    #[cfg(feature = "smoke")]
    let _ = writeln!(serial, "columen: SMOKE IMAGE, for an emulator only");
    #[cfg(feature = "no-iommu")]
    let _ = writeln!(
        serial,
        "columen: IMAGE FOR A MACHINE WITHOUT AN IOMMU, an emulator's"
    );
    let _ = writeln!(serial, "columen: built by {}", env!("COLUMEN_BUILT_BY"));
    let booted = match columen_kernel::boot(&mut machine, &mut serial, handover) {
        Ok(booted) => booted,
        Err(_) => {
            let _ = writeln!(serial, "columen: stopped");
            #[cfg(feature = "test")]
            serial.ports_mut().write(emulator::EXIT, emulator::STOPPED);
            loop {
                machine.core.halt();
            }
        }
    };
    // The machine of the boot core, by the number the boot found
    // for it in the firmware's list.
    let mut ids = [0u32; 64];
    let count = booted.told.processor_count.min(ids.len());
    for (to, from) in ids.iter_mut().zip(booted.told.processors) {
        *to = from.apic;
    }
    let facts = booted.facts;
    let (units, functions, watches, interrupts) =
        columen_kernel::iommu::driven(facts.started.as_ref());
    let setup = Setup {
        core: facts.core,
        cores: ids.get(..count).unwrap_or(&[]),
        kernel_root: machine.core.root(),
        mask: facts.extended.mask,
        fresh: facts.first_state,
        saved_word: facts.extended.saved_word(),
        barrier: facts.barrier,
        // The units the boot started, and the functions behind them:
        // what a group's entries are written from when a device is
        // given out (H5-7), and what is read again of a group's
        // path when one is (H5-14).
        units,
        functions,
        watches,
        interrupts,
        once: facts.once,
        least: facts.least,
        ports: kept(&facts),
    };
    // The smoke image that shows a device's interrupt arriving where
    // nothing holds it back: every entry's interrupt table is said
    // not to be valid (bit 0 of the third word). Its address stays, for
    // the kernel finds a device's group by it.
    // An emulated unit reads an entry each time; a real one would
    // have to be told.
    #[cfg(feature = "smoke-open")]
    {
        use columen_hal::ram::Words as _;
        let mut memory = machine.core.memory();
        for unit in units {
            for entry in 0..0x1_0000u64 {
                let at = unit.table + entry * 32 + 16;
                memory.store(at, memory.load(at) & !1);
            }
        }
        let _ = writeln!(
            serial,
            "columen: SMOKE: no entry of the device tables has a valid interrupt table: device interrupts pass"
        );
    }
    let Some(hw) = Hw::new(machine.core, &setup) else {
        let _ = writeln!(serial, "columen: STOP no machine for the boot core");
        spin(&mut serial)
    };
    let mut hw = hw;
    if columen_hal::x86_64::features::REFUSABLE_TEST {
        serial.text("columen: TEST this kernel may write a register no processor has\n");
    }
    let _ = writeln!(
        serial,
        "columen: {}",
        match watch(&mut hw) {
            Watch::Watched =>
                "a write of the time counter is watched for, by the register for its adjustment",
            Watch::Hosted =>
                "a write of the time counter is not watched for: hosted, where only this kernel writes it",
            Watch::NoRegister =>
                "a write of the time counter is not watched for: the processor has no register for it",
        }
    );
    let hosted =
        columen_hal::x86_64::features::hypervisor(|leaf, subleaf| hw.cpu().cpuid(leaf, subleaf));
    let patience = Patience::new(
        match booted.told.time_hz {
            0 => None,
            hz => Some(hz),
        },
        hosted,
    );
    let _ = writeln!(
        serial,
        "columen: a core waits {} s for the kernel's lock{}{}",
        patience.seconds(),
        if hosted { ", under a hypervisor" } else { "" },
        if patience.timed() {
            ""
        } else {
            ", counted in looks: the time counter's rate is not known"
        }
    );
    // What the cores share and what is this core's own leave the
    // loader's stack for the pages the boot took for them.
    let memory = hw.cpu().memory();
    // SAFETY: the pages are the ones the boot took for the image's
    // shared state (`Platform::state`): free memory that it gave to
    // nothing else, the kernel proper included, and wrote nothing
    // to. Nothing was put there before, and nothing is after.
    let shared = unsafe {
        memory.keep(
            facts.shared,
            SHARED_PAGES,
            Locked::new(Shared {
                booted,
                cell: None,
                answered: [0; 64],
                #[cfg(feature = "test")]
                measured: test::Measured::NONE,
                #[cfg(feature = "test")]
                kinds: [[0; 5]; 8],
                #[cfg(feature = "test")]
                taken_back: 0,
                #[cfg(feature = "test")]
                hasty: None,
                #[cfg(feature = "test")]
                kept_asked: 0,
                #[cfg(feature = "test")]
                traps: [[0, 0, u64::MAX]; 7],
                #[cfg(feature = "test")]
                ways: [0; columen_hal::x86_64::WAYS],
                #[cfg(feature = "sweep")]
                sweeps: sweep::Sweeps::NONE,
                #[cfg(feature = "sweep")]
                trail: sweep::Trail::NONE,
            }),
        )
    };
    let Some(shared) = shared else {
        let _ = writeln!(serial, "columen: STOP no place for what the cores share");
        stopped(hw.cpu_mut(), &mut serial)
    };
    let own = u64::from(facts.core)
        .checked_mul(LOCAL_PAGES)
        .and_then(|pages| pages.checked_mul(columen_hal::x86_64::paging::PAGE))
        .and_then(|bytes| facts.locals.checked_add(bytes))
        .filter(|_| facts.locals != 0)
        .unwrap_or(0);
    // SAFETY: as above, for the pages of this core's own state:
    // each core's are apart, by its number.
    let local = unsafe {
        memory.keep(
            own,
            LOCAL_PAGES,
            Local {
                hw,
                number: facts.core,
                facts,
                shared,
                patience,
                waited: 0,
                held: 0,
                held_by: By::Trap(0, 0),
                #[cfg(feature = "test")]
                held_work: (0, 0),
                #[cfg(feature = "test")]
                held_split: (0, 0),
                #[cfg(feature = "test")]
                step_least: u64::MAX,
                #[cfg(feature = "test")]
                held_over: 0,
                #[cfg(feature = "test")]
                over: [(By::Trap(0, 0), 0, 0, 0); 6],
                #[cfg(feature = "test")]
                busiest: (By::Trap(0, 0), 0, 0, 0),
                #[cfg(feature = "test")]
                held_idle_by: By::Trap(0, 0),
                #[cfg(feature = "test")]
                most_zeroed: 0,
                #[cfg(feature = "test")]
                most_waited: 0,
                #[cfg(feature = "test")]
                all_waited: 0,
                #[cfg(feature = "test")]
                open: [0; 3],
                #[cfg(feature = "test")]
                expected: None,
                #[cfg(feature = "test")]
                asked: None,
                #[cfg(feature = "test")]
                looks: false,
                #[cfg(feature = "test")]
                measures: false,
                #[cfg(feature = "test")]
                said: None,
            },
        )
    };
    let Some(local) = local else {
        let _ = writeln!(
            serial,
            "columen: STOP no place for the boot core's own state"
        );
        spin(&mut serial)
    };
    // The other processors, before the first cell is built: its
    // boot information says which of them run.
    // Before any other processor is started: from here on every
    // line of this core's goes out whole, with the line's turn.
    serial.in_turn(stopping(), local.number);
    let common = start_others(local, &mut serial);
    // Now that every processor that will run does: what they have in
    // common, for the programs.
    {
        let told = match local.lock() {
            Ok(mut shared) => columen_kernel::tell_processors(
                &mut shared.booted,
                |leaf, subleaf| local.hw.cpu().cpuid(leaf, subleaf),
                common,
            )
            .map_err(|_| "the rate page could not be written"),
            Err(why) => Err(lost(&mut serial, why, local.number)),
        };
        match told {
            Ok(told) => {
                let _ = writeln!(
                    serial,
                    "columen: all processors can do {:#x}, registers {:#x}, {} bytes; the boot processor {:#x} more",
                    told.can,
                    told.registers,
                    told.saved,
                    local.facts.can & !told.can
                );
            }
            Err(why) => {
                claim_stop(&mut serial, Some(local.number));
                let _ = writeln!(serial, "columen: STOP {why}");
                stopped(local.hw.cpu_mut(), &mut serial)
            }
        }
    }
    // The first cell is built here, on the loader's stack: the
    // builder keeps lists of what it made, more than a core's own
    // stack is for. The others wait meanwhile; nothing the builder
    // does asks anything of them.
    {
        let mut shared = match local.lock() {
            Ok(shared) => shared,
            Err(why) => {
                let why = lost(&mut serial, why, local.number);
                let _ = writeln!(serial, "columen: STOP {why}");
                stopped(local.hw.cpu_mut(), &mut serial)
            }
        };
        if shared.booted.told.task.is_some() {
            let (words, direct) = (local.hw.cpu().memory(), local.hw.cpu().direct());
            match first::build_from(&mut shared.booted, words, direct, &mut local.hw) {
                Ok(built) => {
                    let _ = writeln!(
                        serial,
                        "columen: first cell built: {} capabilities, {} words of boot information, entry {:#x}",
                        built.objects, built.info_words, built.entry
                    );
                    shared.cell = Some(built);
                }
                Err(refused) => {
                    claim_stop(&mut serial, Some(local.number));
                    let _ = writeln!(
                        serial,
                        "columen: STOP the first cell could not be built: {refused:?}"
                    );
                    stopped(local.hw.cpu_mut(), &mut serial)
                }
            }
        } else {
            let _ = writeln!(serial, "columen: the loader carried no first program");
        }
    }
    if !local.leaves() {
        claim_stop(&mut serial, Some(local.number));
        serial.text("columen: STOP ");
        serial.text(HELD);
        serial.text("\n");
        stopped(local.hw.cpu_mut(), &mut serial)
    }
    // SAFETY: the address is the top of the boot core's stack for
    // calls, which `columen_kernel::boot` mapped writable with
    // nothing mapped below it, looked at again in the tables, and
    // gave to nobody else. `local` is in pages of its own, which
    // stay; this function does nothing more.
    unsafe { Core::run_on(facts.stack, local, on_own_stack) }
}

/// The boot core after its boot, on the stack made for it. The
/// other cores run and wait: they write to the serial line only
/// with the kernel's lock, or to stop the machine.
extern "sysv64" fn on_own_stack(local: &mut Local) -> ! {
    let mut serial = local.serial();
    let _ = writeln!(
        serial,
        "columen: on the boot core's own stack, below {:#x}",
        local.facts.stack
    );
    #[cfg(feature = "test")]
    {
        let facts = local.facts;
        let result = if extended_registers(local.hw.cpu_mut(), &facts) {
            "ok"
        } else {
            "FAILED"
        };
        let _ = writeln!(serial, "COLUMEN-TEST refused-state {result}");
    }
    // A register no processor has: the read and the write are
    // refused, and the kernel goes on from both.
    #[cfg(feature = "test")]
    {
        use columen_hal::x86_64::features::Refusable;
        let read = local.hw.cpu().msr_if_there(Refusable::Absent.number());
        let wrote = local.hw.cpu_mut().set_msr_if_taken(Refusable::Absent, 0);
        let there = local
            .hw
            .cpu()
            .msr_if_there(columen_hal::x86_64::features::control::EFER);
        // That a processor refuses a register it does not have is
        // the rule; that no hypervisor answers for this number is
        // not: one that does is said, and fails nothing.
        let result = match (read, wrote, there) {
            (None, false, Some(_)) => "ok",
            (Some(_), true, Some(_)) => {
                "not refused (the hypervisor takes a register no processor has)"
            }
            _ => "FAILED",
        };
        let _ = writeln!(serial, "COLUMEN-TEST refused-register {result}");
    }
    // What the look at the register for the counter's adjustment
    // costs an entry (review finding C-T-17): under a hypervisor a
    // read of that register may leave the guest. Two readings of
    // the counter with nothing between them are the measure's own
    // cost.
    #[cfg(feature = "test")]
    if local.hw.counter_watched() {
        const LOOKS: u64 = 1024;
        let (mut least, mut sum, mut bare) = (u64::MAX, 0u64, u64::MAX);
        for _ in 0..LOOKS {
            let from = local.hw.cpu().time();
            let between = local.hw.cpu().time();
            let stands = local.hw.counter_stands();
            let to = local.hw.cpu().time();
            let took = to.wrapping_sub(between);
            least = least.min(took);
            sum = sum.saturating_add(took);
            bare = bare.min(between.wrapping_sub(from));
            if !stands {
                break;
            }
        }
        let _ = writeln!(
            serial,
            "columen: TEST a look at the time counter's adjustment took {least} counts at least, {} on average",
            sum / LOOKS
        );
        let _ = writeln!(
            serial,
            "columen: TEST two readings of the time counter lie {bare} counts apart at least"
        );
    }
    #[cfg(feature = "smoke-undefined")]
    {
        let _ = writeln!(serial, "columen: TEST next, an instruction that is none");
        local.hw.cpu_mut().undefined();
        let _ = writeln!(serial, "columen: TEST FAILED the kernel went on after it");
    }
    #[cfg(feature = "smoke-overflow")]
    {
        let _ = writeln!(serial, "columen: TEST next, a stack that runs over");
        let depth = sink(0);
        let _ = writeln!(serial, "columen: TEST FAILED the stack had no end, {depth}");
    }
    // A smoke image raises the debug exception from the kernel and
    // has its entry run the stack over: the exception has a stack
    // of its own, and that ends at a page that is not mapped too.
    #[cfg(feature = "smoke-overflow-own")]
    {
        let _ = writeln!(
            serial,
            "columen: TEST next, an exception's own stack that runs over"
        );
        local.hw.cpu_mut().debug_trap();
        let _ = writeln!(serial, "columen: TEST FAILED the kernel went on after it");
    }
    first_program(local, &mut serial);
    idle(local, &mut serial)
}

/// Nothing left to do on this core.
fn idle(local: &mut Local, serial: &mut Serial<Io>) -> ! {
    if !local.leaves() {
        claim_stop(serial, Some(local.number));
        serial.text("columen: STOP ");
        serial.text(HELD);
        serial.text("\n");
        stopped(local.hw.cpu_mut(), serial)
    }
    serial.text("columen: idle\n");
    #[cfg(feature = "test")]
    serial.ports_mut().write(emulator::EXIT, emulator::BOOTED);
    waiting(local, serial)
}

/// The machine stops, after a line that said why.
fn stopped(core: &mut Core, serial: &mut Serial<Io>) -> ! {
    #[cfg(feature = "test")]
    serial.ports_mut().write(emulator::EXIT, emulator::STOPPED);
    let _ = serial;
    loop {
        core.halt();
    }
}

/// Have the boot core look at its queue of ready threads, where the
/// first cell's thread is, and leave for it. Returns only if there
/// is no first cell.
fn first_program(local: &mut Local, serial: &mut Serial<Io>) {
    let mut shared = match local.lock() {
        Ok(shared) => shared,
        Err(why) => {
            let why = lost(serial, why, local.number);
            claim_stop(serial, Some(local.number));
            let _ = writeln!(serial, "columen: STOP {why}");
            stopped(local.hw.cpu_mut(), serial)
        }
    };
    let Some(built) = shared.cell else { return };
    // The first thread's time is on this core and it was resumed
    // when it was built: it is the head of this core's queue, and
    // the core's first look there finds it.
    let k = &mut shared.booted.kernel;
    let runs = k
        .look_again(local.number, &mut local.hw)
        .and_then(|_| k.thread_on(local.number))
        .map(|runs| runs == Some(built.thread));
    let frame = match (runs, local.hw.broken()) {
        (Ok(true), None) => leave_for(&mut local.hw, &shared.booted, built.thread),
        _ => Err("it was not at the head of the core's queue"),
    };
    // The kernel is left here: the lock with it. A smoke image
    // keeps it, to show that the core is then not let out.
    #[cfg(feature = "smoke-held")]
    core::mem::forget(shared);
    #[cfg(not(feature = "smoke-held"))]
    drop(shared);
    if !local.leaves() {
        claim_stop(serial, Some(local.number));
        serial.text("columen: STOP ");
        serial.text(HELD);
        serial.text("\n");
        stopped(local.hw.cpu_mut(), serial)
    }
    let frame = match frame {
        Ok(frame) => frame,
        Err(why) => {
            claim_stop(serial, Some(local.number));
            let _ = writeln!(
                serial,
                "columen: STOP the boot core cannot run the first program: {why} ({runs:?}, {:?})",
                local.hw.broken()
            );
            stopped(local.hw.cpu_mut(), serial)
        }
    };
    serial.text("columen: a thread runs on the core its time is on, from that core's queue;\n");
    serial.text(
        "columen: nothing moves it to another core; its budget's end takes the core from it\n",
    );
    let _ = writeln!(
        serial,
        "columen: leaving for the first program at {:#x}",
        built.entry
    );
    leave(local, serial, &frame)
}

/// The core leaves the kernel for the thread it runs, whose frame
/// this is. The word above its stack for calls is where the entries
/// find what they work on.
fn leave(local: &mut Local, serial: &mut Serial<Io>, frame: &Frame) -> ! {
    let Some(stack) = local.facts.stack_memory_of(local.number) else {
        claim_stop(serial, Some(local.number));
        serial.text("columen: STOP a core with no stack for calls\n");
        stopped(local.hw.cpu_mut(), serial)
    };
    let kept = stack
        .wrapping_add(columen_hal::x86_64::paging::CALL_PAGES * columen_hal::x86_64::paging::PAGE)
        .wrapping_sub(8);
    let address = core::ptr::from_mut(local).expose_provenance();
    local
        .hw
        .cpu_mut()
        .store_word(kept, u64::try_from(address).unwrap_or(0));
    // SAFETY: the frame is the hardware layer's for the thread the
    // kernel has this core run, in the address space the machine
    // loaded for it, which maps the program with the user's bit at
    // every level. `local` is not used again by this function or
    // its callers, which do not go on: the entries reach it through
    // the word just written.
    unsafe { Core::leave(frame) }
}

/// What the entry code restores so that the cell's thread goes on,
/// with the two bases it has loaded.
fn leave_for(hw: &mut Hw, booted: &Booted<Direct>, thread: Header) -> Result<Frame, &'static str> {
    let frame = hw
        .depart(booted.kernel.mem(), thread)
        .map_err(|why| match why {
            Depart::State(_) => "the processor refused its extended registers",
            Depart::Registers(_) => "its registers are none to leave with",
            Depart::BadObject => "the thread to leave for is none",
        })?;
    let (fs, gs) = hw
        .registers_mut()
        .map_or((0, 0), |r| (r.fs_base, r.gs_base));
    if !hw.cpu_mut().set_bases(fs, gs) {
        return Err("its bases are no addresses");
    }
    Ok(frame)
}

/// The kernel found its own memory wrong: say what it found and
/// where, before the machine stops. A build that sweeps says too what
/// the cores asked for last and the first rule that is broken.
#[cold]
#[inline(never)]
fn wrong(what: Fault, shared: &mut Shared, serial: &mut Serial<Io>) -> &'static str {
    let (name, at) = match what {
        Fault::NoMemory(at) => ("no memory of the kernel's", at.raw()),
        Fault::BadAddress(at) => ("no address", at),
        Fault::NotAnObject(at) => ("no object", at.raw()),
        Fault::Corrupt(at) => ("a value nobody writes", at.raw()),
    };
    serial.text("columen: the kernel found ");
    serial.text(name);
    serial.text(" at ");
    serial.hex(at);
    serial.text("\n");
    #[cfg(feature = "sweep")]
    sweep::tell(shared, at, serial);
    #[cfg(not(feature = "sweep"))]
    let _ = shared;
    "the kernel found its own memory wrong"
}

/// An entry from the program. `Err` with the reason if the machine
/// has to stop; otherwise `frame` is what the entry code restores.
fn user(
    local: &mut Local,
    frame: &mut Frame,
    entry: Entry,
    (fs, gs): (u64, u64),
    exchanged: u64,
    serial: &mut Serial<Io>,
) -> Result<(), &'static str> {
    // A kernel that checks itself uses no register of a program's from
    // here to the way out, or the processor stops it.
    // Every way out to a program allows them again (`Local::leaves`):
    // nothing else makes a program's use of them this fault.
    #[cfg(feature = "sweep")]
    if matches!(entry, Entry::Fault { vector: 7, .. }) {
        return Err("a program was left with its floating-point and vector registers forbidden");
    }
    #[cfg(feature = "sweep")]
    local.hw.cpu_mut().forbid_extended();
    #[cfg(feature = "smoke-sweep-touch")]
    if local.number == 0 {
        local.hw.cpu_mut().touch_extended();
    }
    // The kernel got here without the base of GS, and its own is
    // where the call entry looks for it, whatever the program
    // loaded.
    if local.facts.page_of(local.number) != Some(exchanged) {
        return Err("the base the call entry exchanges is not the kernel's");
    }
    // Nor with the program's flags for the direction of strings or
    // for reaching program memory, whichever way it came in and
    // whatever the program had set (review finding C-R-2).
    if local.hw.cpu().flags() & (flag::DIRECTION | flag::ALIGNMENT_CHECK) != 0 {
        return Err("the kernel was entered with a flag of the program's it must not run with");
    }
    // A test image counts the entries the program made with that
    // flag set, by their kind.
    #[cfg(feature = "test")]
    if frame.rflags & flag::ALIGNMENT_CHECK != 0 {
        let kind = match entry {
            Entry::Call => 0,
            Entry::Fault { .. } => 1,
            Entry::Interrupt(_) => 2,
        };
        if let Some(n) = local.open.get_mut(kind) {
            *n = n.saturating_add(1);
        }
    }
    // Everything from here to the way out is done with the lock.
    #[cfg(feature = "test")]
    let came = local.hw.cpu().time();
    let mut shared = local
        .lock()
        .map_err(|why| lost(serial, why, local.number))?;
    let Some(cell) = shared.cell else {
        return Err("entry from user mode before there is any");
    };
    // The state is whole whenever the lock is free, so this finds what
    // the entry before left.
    #[cfg(feature = "sweep")]
    let hz = local.facts.time.map_or(u64::MAX, |(hz, _)| hz);
    #[cfg(feature = "sweep")]
    if !sweep::entry(&mut shared, cell, serial, hz, || local.hw.cpu().time()) {
        return Err(sweep::BROKEN);
    }
    // And what the core has beside it: at every entry, since it is
    // two registers.
    #[cfg(feature = "sweep")]
    local.hw.agrees(&shared.booted.kernel)?;
    let mut since = local.hw.cpu().time();
    // A test image measures the wait for the lock, and the time the
    // lock is held for a device's interrupt.
    #[cfg(feature = "test")]
    shared.measured.waited.add(since.wrapping_sub(came));
    #[cfg(feature = "test")]
    let of_device = matches!(
        entry,
        Entry::Interrupt(vector) if columen_hal::x86_64::outside_vector(u64::from(vector)).is_some()
    );
    let taken = registers::taken(frame, fs, gs);
    let asked_for = |which: columen_abi::x86_64::Register| {
        taken
            .general
            .get(usize::from(which.raw()))
            .copied()
            .unwrap_or(0)
    };
    // The registers of a trap's number and its message say what
    // the program asked for only where it made a trap.
    let entered_by = match entry {
        Entry::Call => By::Trap(
            asked_for(columen_abi::x86_64::TRAP),
            asked_for(columen_abi::x86_64::INFO),
        ),
        Entry::Fault { vector, .. } => By::Fault(vector),
        Entry::Interrupt(vector) => By::Interrupt(u64::from(vector)),
    };
    #[cfg(feature = "sweep")]
    {
        use columen_abi::x86_64::{CAPABILITY, INFO, TRAP};
        let kind = match entry {
            Entry::Call => 0x100,
            Entry::Fault { vector, .. } => vector,
            Entry::Interrupt(vector) => u64::from(vector),
        };
        let (cores, asks) = (local.number.into(), [TRAP, CAPABILITY, INFO]);
        let words = taken.general.get(8..10).unwrap_or(&[]);
        let word = |n: usize| words.get(n).copied().unwrap_or(0);
        let thread = shared.booted.kernel.running(local.number);
        let thread = thread.ok().and_then(|r| r.thread).unwrap_or(0);
        let [trap, cap, info] = asks.map(asked_for);
        shared
            .trail
            .add([cores, kind, thread, trap, cap, info, word(0), word(1)]);
    }
    local.hw.arrive(taken);
    #[cfg(feature = "test")]
    {
        shared.taken_back = shared.taken_back.max(local.hw.taken_back());
        shared.kept_asked = shared.kept_asked.max(local.hw.kept_asked());
    }
    #[cfg(feature = "test")]
    let ran_before = shared
        .booted
        .kernel
        .running(local.number)
        .ok()
        .and_then(|r| r.thread);
    let cores = u32::try_from(local.facts.processors).unwrap_or(u32::MAX);
    // An interrupt that asks this core may only have been to wake
    // it, sent while its idle word was still set and taken after
    // the core had woken for an earlier one: then there is nothing
    // to answer, and a test image counts no answer.
    let asked = matches!(shared.booted.kernel.is_asked(local.number), Ok(true));
    #[cfg(feature = "test")]
    let zeroed_at = shared.booted.kernel.mem().zeroed();
    #[cfg(feature = "test")]
    let mut touched_at = shared.booted.kernel.mem().touched();
    #[cfg(feature = "test")]
    let most = shared.booted.kernel.most_owed();
    #[cfg(feature = "test")]
    let mut looks = 0u32;
    #[cfg(feature = "test")]
    let asked_at = {
        let _ = local.hw.told();
        local.hw.cpu().time()
    };
    #[cfg(feature = "test")]
    let went = {
        let (expected, asked, said) = (&mut local.expected, &mut local.asked, &mut local.said);
        let (looks, measures) = (&mut local.looks, &mut local.measures);
        call::entered(
            &mut shared.booted.kernel,
            &mut local.hw,
            local.number,
            cores,
            entry,
            |k, r| test::call(k, r, said, expected, asked, (looks, measures), cell.code),
        )
    };
    #[cfg(not(feature = "test"))]
    let went = {
        let _ = (&serial, cell);
        call::entered(
            &mut shared.booted.kernel,
            &mut local.hw,
            local.number,
            cores,
            entry,
            |_, _| false,
        )
    };
    #[cfg(feature = "test")]
    let done_at = local.hw.cpu().time();
    #[cfg(feature = "test")]
    if matches!(entry, Entry::Interrupt(columen_hal::x86_64::TIMER_VECTOR)) {
        keep_hasty(local, &mut shared, came);
    }
    #[cfg(feature = "test")]
    let straight = !matches!(went, Ok(Went::Waiting(_)));
    #[cfg(feature = "test")]
    if of_device {
        let answered = local.hw.cpu().time();
        shared.measured.before.add(asked_at.wrapping_sub(since));
        shared.measured.inside.add(answered.wrapping_sub(asked_at));
        let [set, forgot] = local.hw.told();
        shared.measured.set.add(set);
        shared.measured.forgot.add(forgot);
    }
    // A call that waits for other cores lets them have the lock
    // between its looks, for as long as a core waits for the lock.
    let mut went = went;
    let mut wait = None;
    #[cfg(feature = "test")]
    let mut let_go_at = None;
    if matches!(went, Ok(Went::Waiting(_))) {
        local.waited = local.waited.saturating_add(1);
    }
    while let Ok(Went::Waiting(pending)) = went {
        #[cfg(feature = "test")]
        let zeroed = shared.booted.kernel.mem().zeroed().wrapping_sub(zeroed_at);
        #[cfg(feature = "test")]
        let touched = shared
            .booted
            .kernel
            .mem()
            .touched()
            .wrapping_sub(touched_at);
        drop(shared);
        // The hold ends where the lock is let go: what a test image
        // then writes to the serial line is not in it.
        let now = local.hw.cpu().time();
        #[cfg(feature = "test")]
        test::say(&mut local.said, serial);
        #[cfg(feature = "test")]
        {
            local.most_zeroed = local.most_zeroed.max(zeroed);
            let before = local.held_split.1;
            local.held_split = split(local.held_split, zeroed, now.wrapping_sub(since));
            local.weigh(entered_by, (zeroed, touched), now.wrapping_sub(since), most);
            if local.held_split.1 > before {
                local.held_idle_by = entered_by;
            }
        }
        if now.wrapping_sub(since) > local.held {
            local.held = now.wrapping_sub(since);
            local.held_by = entered_by;
            #[cfg(feature = "test")]
            {
                local.held_work = (zeroed, looks);
            }
        }
        #[cfg(feature = "test")]
        {
            looks = looks.saturating_add(1);
            let_go_at = let_go_at.or(Some(now));
        }
        let wait = wait.get_or_insert_with(|| local.patience.begin(now));
        if !wait.goes_on(now) {
            return Err("other cores did not forget what a call took away");
        }
        core::hint::spin_loop();
        shared = local
            .lock()
            .map_err(|why| lost(serial, why, local.number))?;
        since = local.hw.cpu().time();
        // Other cores had the memory since.
        #[cfg(feature = "test")]
        {
            touched_at = shared.booted.kernel.mem().touched();
        }
        // A core that has a call under way takes no interrupt: the
        // kernel is told of a device's only by a core with nothing
        // of its own to finish (review finding C-H5-34).
        if local.hw.cpu().interrupts_on() {
            return Err("interrupts were on where a call waits for other cores");
        }
        went = call::waited(
            &mut shared.booted.kernel,
            &mut local.hw,
            local.number,
            cores,
            pending,
        );
    }
    #[cfg(feature = "test")]
    if let Some(at) = let_go_at {
        let waited = local.hw.cpu().time().wrapping_sub(at);
        local.most_waited = local.most_waited.max(waited);
        local.all_waited = local.all_waited.saturating_add(waited);
    }
    if local.hw.broken() == Some(columen_hal::x86_64::Broken::CounterMoved) {
        return Err(MOVED);
    }
    if local.hw.broken().is_some() {
        return Err("the machine did what it must not");
    }
    if out_of_step(&local.facts, &shared.booted.kernel) {
        return Err(BEHIND);
    }
    // Another core asked, and this one answered from where its
    // program ran.
    if went.is_ok() && asked && entry == Entry::Interrupt(columen_hal::x86_64::SERVE_VECTOR) {
        let place = usize::try_from(local.number)
            .ok()
            .and_then(|n| shared.answered.get_mut(n));
        if let Some(count) = place {
            *count = count.saturating_add(1);
        }
    }
    match went {
        Err(what) => return Err(wrong(what, &mut shared, serial)),
        Ok(Went::Moved) => return Err(MOVED),
        Ok(Went::Unbuilt(what)) => return Err(what),
        Ok(Went::Waiting(_)) => return Err("a call that waits and was not waited for"),
        Ok(Went::Idle) => gone(local, shared, serial),
        Ok(Went::Back) => {}
        Ok(Went::Fault(why)) => {
            // A test image's program that said it would make the
            // fault goes on where it said. Any other fault is
            // reported where the thread's faults go, or stops the
            // thread; the first program's own thread with nobody to
            // hear of it leaves nothing to go on with.
            #[cfg(feature = "test")]
            let goes_on = test::resume(&mut local.hw, &mut local.expected, why);
            #[cfg(not(feature = "test"))]
            let goes_on = false;
            if !goes_on {
                let k = &mut shared.booted.kernel;
                let reported = call::faulted(k, &mut local.hw, local.number, why);
                let first = shared.cell.map(|cell| cell.thread);
                match reported {
                    Err(what) => return Err(wrong(what, &mut shared, serial)),
                    Ok(told) if told.unheard.is_some() && told.unheard == first => {
                        return Err("the first program's fault, and nobody to hear of it");
                    }
                    Ok(told) => match told.went {
                        Went::Unbuilt(what) => return Err(what),
                        Went::Moved => return Err(MOVED),
                        Went::Idle => gone(local, shared, serial),
                        _ => {}
                    },
                }
            }
        }
    }
    // The thread the program asked to have started, now that its
    // call is made: it joins the queue of the core its time is on,
    // and that core is woken if it is idle.
    #[cfg(feature = "test")]
    if let Some(asked) = local.asked.take() {
        let k = &mut shared.booted.kernel;
        let started = given::give(k, &mut local.hw, asked.thread, asked.begins, asked.stack)
            .is_ok()
            && k.settle_core(local.number, &mut local.hw).is_ok();
        if !started {
            return Err("a test image's thread could not be started");
        }
    }
    // The units' logs, looked at for the program that asked, with
    // the answer in its registers.
    #[cfg(feature = "test")]
    if core::mem::take(&mut local.looks) {
        let mut last = None;
        let count = local
            .hw
            .events(columen_hal::x86_64::iommu::MOST_EVENTS, |_, event| {
                last = Some(event)
            });
        if local.hw.broken().is_some() {
            return Err("an iommu's log says a fault of the iommu's own");
        }
        if let Some(r) = local.hw.registers_mut() {
            test::looked(r, count, last);
        }
    }
    // What the core runs now, which need not be what it ran when it
    // came: answering another core on the way may have stopped the
    // thread. A core that runs nothing never goes back to a program
    // (review finding C-H4-1).
    let runs = shared.booted.kernel.thread_on(local.number);
    let runs = match runs {
        Ok(runs) => runs,
        Err(what) => return Err(wrong(what, &mut shared, serial)),
    };
    let Some(thread) = runs else {
        gone(local, shared, serial)
    };
    // (Written so that the frame is copied once: the check of the
    // image refuses a call through a pointer on this path, and two
    // copies have the compiler keep the copying function's address
    // in a register.)
    match leave_for(&mut local.hw, &shared.booted, thread) {
        Ok(new) => *frame = new,
        Err(why) => return Err(why),
    }
    #[cfg(feature = "test")]
    let mut measured = None;
    #[cfg(feature = "test")]
    let mut spent = None;
    #[cfg(feature = "test")]
    {
        if of_device {
            let held = local.hw.cpu().time().wrapping_sub(since);
            shared.measured.held.add(held);
        }
        if core::mem::take(&mut local.measures) {
            measured = Some(shared.measured.take());
            spent = test::spent(
                &shared.booted.kernel,
                u32::try_from(local.facts.processors).unwrap_or(u32::MAX),
            );
        }
    }
    #[cfg(feature = "test")]
    for (sum, n) in shared.ways.iter_mut().zip(local.hw.ways()) {
        *sum = sum.wrapping_add(n);
    }
    #[cfg(feature = "test")]
    let zeroed = shared.booted.kernel.mem().zeroed().wrapping_sub(zeroed_at);
    #[cfg(feature = "test")]
    let touched = shared
        .booted
        .kernel
        .mem()
        .touched()
        .wrapping_sub(touched_at);
    #[cfg(feature = "test")]
    if straight && zeroed == 0 {
        let runs = shared
            .booted
            .kernel
            .running(local.number)
            .ok()
            .and_then(|r| r.thread);
        let base = match entry {
            Entry::Call => 0,
            Entry::Interrupt(columen_hal::x86_64::TIMER_VECTOR) => 2,
            Entry::Interrupt(columen_hal::x86_64::SERVE_VECTOR) => 4,
            _ => 6,
        };
        let kernel = done_at.wrapping_sub(asked_at);
        if base == 0 && runs != ran_before {
            let number = usize::try_from(asked_for(columen_abi::x86_64::TRAP)).unwrap_or(0);
            if let Some([count, sum, least]) = shared.traps.get_mut(number) {
                *count = count.wrapping_add(1);
                *sum = sum.wrapping_add(kernel);
                *least = kernel.min(*least);
            }
        }
        let out = local.hw.cpu().time();
        let parts = [
            1,
            since.wrapping_sub(came),
            asked_at.wrapping_sub(since),
            kernel,
            out.wrapping_sub(done_at),
        ];
        if let Some(sums) = shared.kinds.get_mut(base + usize::from(runs != ran_before)) {
            for (sum, part) in sums.iter_mut().zip(parts) {
                *sum = sum.wrapping_add(part);
            }
        }
    }
    drop(shared);
    // The hold ends here, before a test image writes what it
    // measured: those lines took the serial line's time, not the
    // lock's (review finding C-T-11).
    let held = local.hw.cpu().time().wrapping_sub(since);
    #[cfg(feature = "test")]
    test::tell(
        &mut measured,
        spent,
        local.facts.time.map(|(hz, _)| hz),
        serial,
    );
    #[cfg(feature = "test")]
    {
        local.most_zeroed = local.most_zeroed.max(zeroed);
        let before = local.held_split.1;
        local.held_split = split(local.held_split, zeroed, held);
        local.weigh(entered_by, (zeroed, touched), held, most);
        if local.held_split.1 > before {
            local.held_idle_by = entered_by;
        }
    }
    if held > local.held {
        local.held = held;
        local.held_by = entered_by;
        #[cfg(feature = "test")]
        {
            local.held_work = (zeroed, looks);
        }
    }
    #[cfg(feature = "test")]
    test::say(&mut local.said, serial);
    if !local.leaves() {
        return Err(HELD);
    }
    Ok(())
}

/// The core runs no thread any more: its queue was empty and its
/// idle word is set. When the first program's thread has stopped for
/// good (it is not resumed, which is how the first program ends),
/// the core it began on says so and ends a test image's run; any
/// other core, and that core while the first program only waits for
/// something, waits for what it is asked or woken for next.
fn gone(local: &mut Local, shared: Guard<'static, Shared, Halt>, serial: &mut Serial<Io>) -> ! {
    let ended = shared.cell.is_none_or(|cell| {
        cell.thread
            .is_started(shared.booted.kernel.mem())
            .map_or(true, |started| !started)
    });
    drop(shared);
    #[cfg(feature = "test")]
    test::say(&mut local.said, serial);
    if local.number == local.facts.core && ended {
        finish(local)
    }
    #[cfg(feature = "turns")]
    {
        serial.text("columen: TEST core ");
        serial.decimal(u64::from(local.number));
        serial.text(" runs no thread any more, and waits\n");
    }
    waiting(local, serial)
}

/// An interrupt of a timer that came long before its count.
#[cfg(feature = "test")]
#[derive(Clone, Copy)]
struct Hasty {
    core: u32,
    /// When it was taken, by the processor's counter.
    came: u64,
    by: u64,
    /// What the timer's register said then.
    register: Option<u64>,
    doings: columen_hal::x86_64::Doings,
}

/// Keep what this core did with its timer, if the interrupt it took
/// at `came` is the first that came long before its count. A frame of
/// its own: the record is large.
#[cfg(feature = "test")]
#[inline(never)]
fn keep_hasty(local: &Local, shared: &mut Shared, came: u64) {
    let much = local.facts.time.map_or(0, |(hz, _)| hz / 50_000);
    let by = shared.booted.kernel.early_far(local.number).unwrap_or(0);
    if by > much && shared.hasty.is_none() {
        shared.hasty = Some(Hasty {
            core: local.number,
            came,
            by,
            register: local.hw.timer_register(),
            doings: local.hw.doings(),
        });
    }
}

#[cfg(feature = "test")]
impl Hasty {
    /// One line for each thing the core did, the oldest first.
    fn say(&self, serial: &mut Serial<Io>) {
        serial.text("columen: TEST the first such came on core ");
        serial.decimal(self.core.into());
        serial.text(" at ");
        serial.decimal(self.came);
        serial.text(", early by ");
        serial.decimal(self.by);
        if let Some(register) = self.register {
            serial.text(", the register held ");
            serial.decimal(register);
        }
        serial.text("\n");
        let (newer, older) = self
            .doings
            .last
            .split_at_checked(self.doings.next)
            .unwrap_or_default();
        for &(now, at) in older.iter().chain(newer).filter(|(now, _)| *now != 0) {
            use columen_hal::x86_64::Doings;
            let (said, set) = match at {
                Doings::HANDLED => ("columen: TEST  another interrupt was handled at ", false),
                Doings::FIRED => (
                    "columen: TEST  the timer's interrupt was handled at ",
                    false,
                ),
                _ => ("columen: TEST  the timer was set at ", true),
            };
            serial.text(said);
            serial.decimal(now & !Doings::WAITS);
            if set {
                serial.text(" for ");
                serial.decimal(at);
            }
            if now & Doings::WAITS != 0 {
                serial.text(", and one of the timer's waited");
            }
            serial.text("\n");
        }
    }
}

/// The first program has left the core for good.
fn finish(local: &mut Local) -> ! {
    let mut serial = local.serial();
    #[cfg(feature = "sweep")]
    if let Ok(mut shared) = local.lock() {
        let whole = sweep::last(&mut shared, &mut serial, || local.hw.cpu().time());
        drop(shared);
        if !whole {
            serial.text("columen: STOP ");
            serial.text(sweep::BROKEN);
            serial.text("\n");
            stopped(local.hw.cpu_mut(), &mut serial)
        }
    }
    #[cfg(feature = "test")]
    counted(local, &mut serial);
    serial.text("columen: the first program left the core\n");
    idle(local, &mut serial)
}

/// What a test image counted, said when the first program has left the
/// core. A function of its own: what it holds is on the stack while it
/// speaks, and not under everything the core does afterwards.
#[cfg(feature = "test")]
#[inline(never)]
fn counted(local: &mut Local, serial: &mut Serial<Io>) {
    // What the other cores did for this one's calls, read before the
    // line's turn is taken: no lock is waited for with the turn. No
    // call of the program is under way, so nothing is asked of them
    // now.
    let answered = local.lock().ok().map(|shared| shared.answered);
    // How many SchedContexts have time without an end on each core:
    // each is a core that can be kept for good.
    let endless = {
        let cores = u32::try_from(local.facts.processors).unwrap_or(u32::MAX);
        local.lock().ok().map(|shared| {
            let mut counts = [0u8; 64];
            for (core, count) in (0..cores).zip(counts.iter_mut()) {
                let n = shared.booted.kernel.endless_on(core).unwrap_or(u64::MAX);
                *count = u8::try_from(n).unwrap_or(u8::MAX);
            }
            counts
        })
    };
    // By how much a core's time counter was seen behind another's
    // since they started: every count is read under the kernel's
    // lock, so none lies below an earlier one on a machine whose
    // counters are in step.
    let back = local
        .lock()
        .ok()
        .map(|shared| shared.booted.kernel.went_back());
    let kinds = local
        .lock()
        .ok()
        .map(|shared| (shared.kinds, shared.traps, shared.ways));
    // What was run past budgets and is owed by nobody, on all cores,
    // and the most of one such run that is owed.
    let forgiven = local.lock().ok().map(|shared| {
        let k = &shared.booted.kernel;
        let cores = u32::try_from(local.facts.processors).unwrap_or(0);
        let sum = (0..cores).fold(0u64, |sum, core| {
            sum.saturating_add(k.forgiven(core).unwrap_or(u64::MAX))
        });
        (sum, k.most_owed())
    });
    // How many calls met a server of a lower level than their own.
    let below = local
        .lock()
        .ok()
        .map(|shared| shared.booted.kernel.met_below());
    // How many interrupts of a timer a host took back.
    let taken_back = local.lock().ok().map(|shared| shared.taken_back);
    // And how often a program asked for a port the kernel keeps.
    let kept_asked = local.lock().ok().map(|shared| shared.kept_asked);
    // How many interrupts of a timer came before the count it was
    // set for: none, unless a timer runs at another rate than the
    // kernel measured.
    let hasty = local.lock().ok().and_then(|shared| shared.hasty);
    let early = {
        let cores = u32::try_from(local.facts.processors).unwrap_or(u32::MAX);
        local.lock().ok().map(|shared| {
            (0..cores).fold(
                (0u64, 0u64, 0u64, ((0u64, 0u32), 0u64)),
                |(sum, most, far, late), core| {
                    let k = &shared.booted.kernel;
                    (
                        sum.saturating_add(k.early(core).unwrap_or(u64::MAX)),
                        most.max(k.early_by(core).unwrap_or(u64::MAX)),
                        far.max(k.early_far(core).unwrap_or(u64::MAX)),
                        (
                            late.0.max((k.late_by(core).unwrap_or(u64::MAX), core)),
                            late.1.max(k.overrun(core).unwrap_or(u64::MAX)),
                        ),
                    )
                },
            )
        })
    };
    {
        use columen_hal::x86_64::paging::{CALL_PAGES, PAGE, STACK_FILL};
        let facts = local.facts;
        let words = CALL_PAGES * PAGE / 8;
        let unused = (0..words)
            .take_while(|i| {
                local
                    .hw
                    .cpu()
                    .load_word(facts.stack_memory.wrapping_add(i * 8))
                    == STACK_FILL
            })
            .count();
        let used = words.saturating_sub(u64::try_from(unused).unwrap_or(0)) * 8;
        serial.text("columen: TEST the call stack was used to a depth of ");
        serial.decimal(used);
        serial.text(" bytes of ");
        serial.decimal(words * 8);
        serial.text("\n");
        let (kinds, traps, ways) =
            kinds.unwrap_or(([[0; 5]; 8], [[0; 3]; 7], [0; columen_hal::x86_64::WAYS]));
        for (way, n) in WAYS.iter().zip(ways) {
            serial.text("columen: TEST short path: ");
            serial.text(way);
            serial.text(" ");
            serial.decimal(n);
            serial.text("\n");
        }
        for (name, k) in KINDS.iter().zip(kinds) {
            let each = |sum: u64| sum.checked_div(k[0]).unwrap_or(0);
            serial.text("columen: TEST entries: ");
            serial.text(name);
            for (what, n) in [
                (": count ", k[0]),
                (", each on average waited ", each(k[1])),
                (", way in ", each(k[2])),
                (", kernel ", each(k[3])),
                (", way out ", each(k[4])),
            ] {
                serial.text(what);
                serial.decimal(n);
            }
            serial.text("\n");
        }
        for (number, [count, sum, least]) in (0u64..).zip(traps).filter(|(_, t)| t[0] != 0) {
            serial.text("columen: TEST traps to another thread: number ");
            serial.decimal(number);
            serial.text(", count ");
            serial.decimal(count);
            serial.text(", kernel ");
            serial.decimal(sum.checked_div(count).unwrap_or(0));
            serial.text(" on average, the least ");
            serial.decimal(least);
            serial.text("\n");
        }
        serial.text("columen: TEST the kernel's lock was held for at most ");
        serial.decimal(local.held);
        serial.text(" counts of the time counter by one entry from the program\n");
        serial.text("columen: TEST that entry was ");
        local.held_by.say(serial);
        serial.text("\n");
        serial.text("columen: TEST for that entry the kernel had zeroed ");
        serial.decimal(local.held_work.0.saturating_mul(8));
        serial.text(" bytes and looked for other cores' answers ");
        serial.decimal(u64::from(local.held_work.1));
        serial.text(" times\n");
        serial.text("columen: TEST the lock was held for at most ");
        serial.decimal(local.held_split.0);
        serial.text(" counts by an entry that zeroed a whole step, and ");
        serial.decimal(local.held_split.1);
        serial.text(" by one that zeroed nothing\n");
        // The bound on what a run past a budget costs is to be no
        // less than the kernel's own longest work, or a thread could
        // have the difference for nothing. The least of those holds
        // is without what a hypervisor added to the others.
        let most = forgiven.map_or(0, |(_, most)| most);
        serial.text(if local.step_least <= most {
            "columen: TEST a whole step is held for "
        } else {
            "columen: TEST FAILED a whole step is held for "
        });
        serial.decimal(local.step_least);
        serial.text(" counts at least, and ");
        serial.decimal(u64::from(local.held_over));
        serial.text(" holds were longer than the ");
        serial.decimal(most);
        serial.text(" a run past a budget costs\n");
        let told = local
            .over
            .iter()
            .take(usize::try_from(local.held_over).unwrap_or(0))
            .map(|of| ("a hold longer than that", of));
        for (what, (by, held, touched, ended)) in
            core::iter::once(("the most work in one hold", &local.busiest)).chain(told)
        {
            serial.text("columen: TEST ");
            serial.text(what);
            serial.text(": ");
            by.say(serial);
            serial.text(", ");
            serial.decimal(*touched);
            serial.text(" accesses in ");
            serial.decimal(*held);
            serial.text(" counts, up to the count ");
            serial.decimal(*ended);
            serial.text("\n");
        }
        serial.text("columen: TEST the one that zeroed nothing was ");
        local.held_idle_by.say(serial);
        serial.text("\n");
        serial.text("columen: TEST no entry from the program had the kernel zero more than ");
        serial.decimal(local.most_zeroed.saturating_mul(8));
        serial.text(" bytes\n");
        serial.text("columen: TEST the program had its flag for reaching its memory set at ");
        for (n, what) in local
            .open
            .iter()
            .zip([" calls, ", " faults and ", " interrupts\n"])
        {
            serial.decimal(u64::from(*n));
            serial.text(what);
        }
        if let Some(answered) = answered {
            serial.text("columen: TEST ");
            serial.decimal(u64::from(local.waited));
            serial
                .text(" calls waited for other cores to forget what they took away, for at most ");
            serial.decimal(local.most_waited);
            serial.text(" counts");
            for (core, count) in (0u64..).zip(answered).filter(|(_, n)| *n != 0) {
                serial.text("; core ");
                serial.decimal(core);
                serial.text(" answered ");
                serial.decimal(u64::from(count));
                serial.text(" times");
            }
            serial.text("\n");
            serial.text("columen: TEST all those waits together were ");
            serial.decimal(local.all_waited);
            serial.text(" counts\n");
        }
        if let Some(endless) = endless {
            serial.text("columen: TEST time without an end is in");
            for (core, count) in (0u64..).zip(endless).filter(|(_, n)| *n != 0) {
                serial.text(" ");
                serial.decimal(u64::from(count));
                serial.text(" on core ");
                serial.decimal(core);
                serial.text(";");
            }
            serial.text(" no more\n");
        }
        if let Some(below) = below {
            // Such a call waits behind every thread of a level
            // between the two (kernel spec §8.3).
            serial.text("columen: TEST calls that met a server of a lower level: ");
            serial.decimal(below);
            serial.text("\n");
        }
        if let Some(back) = back {
            let most = local
                .facts
                .time
                .map_or(u64::MAX, |(hz, _)| hz / others::STEP_PART * 2);
            if back > most {
                serial.text("columen: TEST FAILED a core's time counter was ");
                serial.decimal(back);
                serial.text(
                    " counts behind another's, more than twice the bound of a started processor\n",
                );
            } else {
                serial.text(
                    "columen: TEST no core's time counter was seen behind another's by more than ",
                );
                serial.decimal(back);
                serial.text(" counts\n");
            }
        }
        if let Some(taken_back) = taken_back {
            serial.text("columen: TEST ");
            serial.decimal(taken_back);
            serial.text(" interrupts of a timer waited and were taken back by a host, on one core at most\n");
        }
        if let Some(kept_asked) = kept_asked {
            serial.text("columen: TEST ");
            serial.decimal(kept_asked);
            serial
                .text(" accesses to ports the kernel keeps were asked for, on one core at most\n");
        }
        if let Some((early, by, far, late)) = early {
            // How late the kernel ended a wait or a budget at most:
            // what a core in the kernel, a core with its interrupts
            // off or a hypervisor adds to a deadline.
            serial.text("columen: TEST the latest end of a wait or a budget came ");
            serial.decimal(late.0 .0);
            serial.text(" counts after its count, on core ");
            serial.decimal(late.0 .1.into());
            serial.text("\n");
            serial.text("columen: TEST a budget was run past its end by ");
            serial.decimal(late.1);
            serial.text(" counts at most\n");
            if let Some((gone, most)) = forgiven {
                serial.text("columen: TEST of what budgets were run past their ends, ");
                serial.decimal(gone);
                serial.text(" counts are owed by nobody, and ");
                serial.decimal(most);
                serial.text(" at most of one run\n");
            }
            serial.text("columen: TEST ");
            serial.decimal(early);
            serial.text(" interrupts of a timer came before the count it was set for, by ");
            serial.decimal(by);
            serial.text(" counts at most\n");
            // A hypervisor's timer may come a little early, by an
            // amount. A timer at a wrong rate comes early by a part
            // of the wait: more than a 1024th of it and more than a
            // 50000th of a second is that.
            let much = local.facts.time.map_or(0, |(hz, _)| hz / 50_000);
            if far > much {
                serial.text("columen: TEST FAILED a timer came early by ");
                serial.decimal(far);
                serial.text(" counts, more than a 1024th of its wait\n");
                if let Some(hasty) = hasty {
                    hasty.say(serial);
                }
            } else {
                serial.text(
                    "columen: TEST no timer came early by more than a 1024th of its wait and a 50000th of a second\n",
                );
            }
        }
        // A unit that reads what it is told never leaves its command
        // buffer full: a look that found it so is a unit that fell
        // behind, and each is counted.
        let waited = local.hw.seen().waited;
        serial.text("columen: TEST a command to an IOMMU waited for room in its buffer for ");
        serial.decimal(waited);
        serial.text(" looks\n");
    }
}

/// The extended registers, as a thread's are loaded and saved: the
/// first state loads; what was saved loads again; a saved area the
/// processor must refuse is refused, the kernel goes on, and the
/// first state loads after it.
/// The sweeps of the kernel's whole state (core design §4w).
#[cfg(feature = "sweep")]
mod sweep {
    use super::{Cell, Io, Serial, Shared};
    use columen_core::{Broken, Count, Fault, Header, Phys, Swept};
    use columen_hal::uart::Log as _;

    /// A sweep at each so manyth entry from a program.
    const EACH: u32 = 64;
    /// Seconds after which a run is one that should have ended.
    const LONG: u64 = 90;
    pub const BROKEN: &str = "the kernel's state is not whole";

    pub struct Sweeps {
        entries: u32,
        made: u32,
        /// The object the next one counts for.
        next: u32,
        /// Counts of the time counter the longest took.
        longest: u64,
        /// When the first was, until the run was said to go on.
        began: Option<u64>,
    }

    impl Sweeps {
        pub const NONE: Sweeps = Sweeps {
            entries: 0,
            made: 0,
            next: 0,
            longest: 0,
            began: Some(0),
        };
    }

    /// The last entries from programs, of all cores: the core, the
    /// vector (0x100 for a call), the thread, and the registers with
    /// the trap's number, the capability, the message's header and its
    /// first two words.
    pub struct Trail {
        entries: [[u64; 8]; 48],
        next: usize,
    }

    impl Trail {
        pub const NONE: Trail = Trail {
            entries: [[0; 8]; 48],
            next: 0,
        };

        pub fn add(&mut self, entry: [u64; 8]) {
            if let Some(at) = self.entries.get_mut(self.next) {
                *at = entry;
            }
            self.next = self.next.wrapping_add(1) % self.entries.len();
        }
    }

    /// A thread: where it is, what it waits in (1 a call, 2 a receive,
    /// 3 an answer, 4 a notification), whether it can run and whether
    /// its time has some left, its level, its deadline, whether it is
    /// queued, its time and what is left of it.
    fn thread<M: columen_core::Mem>(
        k: &columen_core::Kernel<M>,
        t: Header,
        serial: &mut Serial<Io>,
    ) {
        use columen_core::Waiting;
        let or = |n: Option<u64>| n.unwrap_or(u64::MAX);
        let time = k.sched_of(t).ok().flatten();
        let wait = match k.wait_of(t).ok().flatten() {
            None => 0,
            Some(Waiting::Calling(_)) => 1,
            Some(Waiting::Receiving(..)) => 2,
            Some(Waiting::Answering(_)) => 3,
            Some(Waiting::Notified(_)) => 4,
        };
        for word in [
            t.at().raw(),
            wait,
            or(k.can_run(t).ok().map(u64::from)),
            or(k.runs_in_time(t).ok().map(u64::from)),
            or(k.priority_of(t).ok().map(|(level, _)| level.into())),
            or(k.deadline_of(t).ok().flatten()),
            or(k.timer_core(t).ok().map(u64::from)),
            time.map_or(0, |s| s.at().raw()),
            or(time.and_then(|s| k.left_of(s).ok().flatten())),
        ] {
            serial.text(" ");
            serial.hex(word);
        }
        serial.text("\n");
    }

    /// What the cores and the first program do now.
    fn status(shared: &Shared, cell: Cell, now: u64, serial: &mut Serial<Io>) {
        let k = &shared.booted.kernel;
        let or = |n: Option<u64>| n.unwrap_or(u64::MAX);
        serial.text("columen: now ");
        serial.hex(now);
        serial.text(" the first program's thread");
        thread(k, cell.thread, serial);
        for core in 0..64 {
            if !matches!(k.has_started(core), Ok(true)) {
                continue;
            }
            serial.text("columen: core");
            for word in [
                core.into(),
                or(k.is_idle(core).ok().map(u64::from)),
                or(k.is_asked(core).ok().map(u64::from)),
                or(k.timer_of(core).ok().flatten()),
                or(k.armed(core).ok().flatten()),
                or(k.wants(core).ok().flatten()),
            ] {
                serial.text(" ");
                serial.hex(word);
            }
            serial.text("\n");
            if let Ok(Some(t)) = k.thread_on(core) {
                serial.text("columen: runs");
                thread(k, t, serial);
            }
            let mut at = k.ready_head(core).ok().flatten();
            for _ in 0..8 {
                let Some(t) = at else { break };
                serial.text("columen: ready");
                thread(k, t, serial);
                at = k.ready_after(t).ok().flatten();
            }
        }
    }

    /// Say what the cores asked for last, oldest first, what is at the
    /// place where the kernel found a fault, and the first rule that is
    /// broken.
    pub fn tell(shared: &mut Shared, at: u64, serial: &mut Serial<Io>) {
        use columen_core::Mem as _;
        let (older, newer) = (shared.trail.next.., ..shared.trail.next);
        let entries = &shared.trail.entries;
        for part in [entries.get(older), entries.get(newer)] {
            for entry in part.unwrap_or(&[]).iter().filter(|e| e[2] != 0) {
                serial.text("columen: entry");
                for word in entry {
                    serial.text(" ");
                    serial.hex(*word);
                }
                serial.text("\n");
            }
        }
        let from = at & !0x3f;
        for line in 0..6u64 {
            let start = from.wrapping_add(line * 64);
            serial.text("columen: at ");
            serial.hex(start);
            serial.text(":");
            for n in 0..8u64 {
                let place = Phys::new(start.wrapping_add(n * 8));
                let word = place.and_then(|p| shared.booted.kernel.mem().load(p).ok());
                serial.text(" ");
                serial.hex(word.unwrap_or(u64::MAX));
            }
            serial.text("\n");
        }
        let _ = sweep(shared, Count::All, serial, || 0);
    }

    /// Before the work of an entry. Whether the state is whole.
    pub fn entry(
        shared: &mut Shared,
        cell: Cell,
        serial: &mut Serial<Io>,
        hz: u64,
        time: impl Fn() -> u64,
    ) -> bool {
        if let Err(broken) = shared.booted.kernel.sweep_runs() {
            say(broken, serial);
            return false;
        }
        shared.sweeps.entries = shared.sweeps.entries.wrapping_add(1);
        if !shared.sweeps.entries.is_multiple_of(EACH) {
            return true;
        }
        damage(shared, cell);
        // A run that does not come to its end says once what it does.
        match shared.sweeps.began {
            Some(0) => shared.sweeps.began = Some(time()),
            Some(at) if time().wrapping_sub(at).checked_div(hz) >= Some(LONG) => {
                shared.sweeps.began = None;
                serial.text("columen: TEST the run goes on; what was asked for last:\n");
                status(shared, cell, time(), serial);
                tell(shared, 0, serial);
            }
            _ => {}
        }
        let next = shared.sweeps.next;
        match sweep(shared, Count::One(next), serial, time) {
            Some(swept) => {
                let after = next.checked_add(1).filter(|n| *n < swept.objects);
                shared.sweeps.next = after.unwrap_or(0);
                true
            }
            None => false,
        }
    }

    /// The last one, with the counts of every object.
    pub fn last(shared: &mut Shared, serial: &mut Serial<Io>, time: impl Fn() -> u64) -> bool {
        let Some(swept) = sweep(shared, Count::All, serial, time) else {
            return false;
        };
        for (text, n) in [
            (
                "columen: TEST the state was swept ",
                shared.sweeps.made.into(),
            ),
            (" times and is whole: ", swept.objects.into()),
            (" objects, ", swept.caps.into()),
            (" capabilities; the longest took ", shared.sweeps.longest),
        ] {
            serial.text(text);
            serial.decimal(n);
        }
        serial.text(" counts\n");
        true
    }

    fn sweep(
        shared: &mut Shared,
        count: Count,
        serial: &mut Serial<Io>,
        time: impl Fn() -> u64,
    ) -> Option<Swept> {
        let began = time();
        let from = shared.booted.sweeps_from.iter();
        let from = from.filter(|at| **at != 0).filter_map(|at| Phys::new(*at));
        let found = shared.booted.kernel.sweep(from, count);
        let took = time().wrapping_sub(began);
        shared.sweeps.made = shared.sweeps.made.saturating_add(1);
        shared.sweeps.longest = shared.sweeps.longest.max(took);
        match found {
            Ok(swept) => Some(swept),
            Err(broken) => {
                say(broken, serial);
                None
            }
        }
    }

    /// Which rule, by its row in the design's table, and where.
    fn say(broken: Broken, serial: &mut Serial<Io>) {
        let row = columen_core::Rule::ALL
            .iter()
            .position(|r| *r == broken.rule);
        serial.text("columen: the sweep found rule ");
        serial.decimal(row.and_then(|n| u64::try_from(n).ok()).unwrap_or(u64::MAX));
        serial.text(" broken at ");
        serial.decimal(broken.at);
        let (what, at) = match broken.fault {
            None => ("", 0),
            Some(Fault::NoMemory(at)) => (", no memory at ", at.raw()),
            Some(Fault::BadAddress(at)) => (", a bad address, ", at),
            Some(Fault::NotAnObject(at)) => (", nothing that verifies at ", at.raw()),
            Some(Fault::Corrupt(at)) => (", a word nothing writes at ", at.raw()),
        };
        if !what.is_empty() {
            serial.text(what);
            serial.decimal(at);
        }
        serial.text("\n");
    }

    /// The first program's thread gets a highest level its time does
    /// not have.
    #[cfg(feature = "smoke-sweep-damaged")]
    fn damage(shared: &mut Shared, cell: Cell) {
        use columen_core::Mem;
        const RANK: u64 = 135;
        const MOST: u64 = 1 << 8;
        if shared.sweeps.made != 3 {
            return;
        }
        let k = &mut shared.booted.kernel;
        let at = cell.thread.body(k.mem()).ok().and_then(|b| b.word(RANK));
        if let Some((at, was)) = at.and_then(|at| Some((at, k.mem().load(at).ok()?))) {
            let _ = k.mem_mut().store(at, was ^ MOST);
        }
    }

    #[cfg(not(feature = "smoke-sweep-damaged"))]
    fn damage(_: &mut Shared, _: Cell) {}
}

#[cfg(feature = "test")]
fn extended_registers(core: &mut Core, facts: &Facts) -> bool {
    use columen_hal::ram::Words;
    let (Some(spare), mask) = (facts.spare, facts.extended.mask) else {
        return false;
    };
    let first = core.restore(facts.first_state, mask);
    core.save(spare, mask);
    let again = core.restore(spare, mask);
    // No processor loads this: in the compacted form the word lacks
    // its mark, in the standard form it must be zero.
    let mut memory = core.memory();
    memory.store(
        spare.wrapping_add(columen_hal::x86_64::extended::FORMAT_WORD),
        1,
    );
    let refused = !core.restore(spare, mask);
    let after = core.restore(facts.first_state, mask);
    first && again && refused && after
}

/// Calls itself until the stack is used up. A smoke image shows with
/// it that below the stack is a page that is not mapped.
#[cfg(any(
    feature = "smoke-overflow",
    feature = "smoke-overflow-other",
    feature = "smoke-overflow-own"
))]
#[inline(never)]
fn sink(depth: u64) -> u64 {
    let mut room = [depth; 64];
    let room = core::hint::black_box(&mut room);
    match (room.first(), room.last()) {
        (Some(&u64::MAX), _) | (None, _) | (_, None) => 0,
        (Some(first), Some(last)) => sink(first.wrapping_add(1)).wrapping_add(*last),
    }
}

/// What the entry code calls at every exception, interrupt and
/// call, with what it saved and where this core's own addresses
/// begin. What happens is decided in `columen-kernel`.
// SAFETY: the name is the one the entry code calls
// (`columen_arch_x86_64::entry`), and no other symbol of the image
// has it. The entry code passes the address of the words it pushed
// on the stack it runs on, which nothing else names while this
// function runs.
#[unsafe(no_mangle)]
extern "sysv64" fn columen_trap(frame: &mut Frame, own: u64) {
    #[cfg(feature = "smoke-overflow-own")]
    if frame.vector == u64::from(vector::DEBUG) {
        let _ = sink(0);
    }
    // SAFETY: only the entry code calls this function (its name is
    // used nowhere else), and the value is dropped when it returns.
    let mut entered = unsafe { Entered::take() };
    let told = Told {
        // The register is only about a debug exception, and reading
        // it here sets it back.
        debug: if frame.vector == u64::from(vector::DEBUG) {
            entered.debug_status()
        } else {
            0
        },
        address: entered.fault_address(),
    };
    let restore = entered.recoverable();
    let [read, write] = entered.refusable();
    let calls = entered.calls();
    let places = Places {
        restore: restore.at,
        refused: restore.failed,
        registers: [(read.at, read.failed), (write.at, write.failed)],
        call: calls.call,
        call_32: calls.call_32,
        idle: start::idled(),
    };
    let mut serial = Serial::resume(entered.io(), COM1);
    let stop = |entered: &mut Entered, serial: &mut Serial<Io>| -> ! {
        #[cfg(feature = "test")]
        serial.ports_mut().write(emulator::EXIT, emulator::STOPPED);
        let _ = serial;
        loop {
            entered.halt();
        }
    };
    let core = columen_hal::x86_64::paging::core_at(own, columen_hal::x86_64::paging::MOST_CORES);
    let number = core.and_then(|n| u32::try_from(n).ok());
    let own_tables = entered.own_tables();
    match trap(
        frame,
        told,
        places,
        || entered.call_mask(),
        core,
        &mut serial,
        cfg!(feature = "test"),
        // Before the kernel has tables of its own there is one core
        // and nothing shared. After, every stop is claimed, also one
        // on a stack that is no core's.
        own_tables && stopping().claimed(),
        || {
            !own_tables
                || stopping().claim_saying(number, |step| match step {
                    Step::Had => said_first(&mut Serial::resume(entered.io(), COM1), number),
                    Step::Tell(id) => entered.io().stop(id),
                })
        },
    ) {
        Trapped::Return => {}
        Trapped::Asked => entered.handled(),
        Trapped::Stop => stop(&mut entered, &mut serial),
        // Another core says why the machine stops.
        Trapped::Halt => loop {
            entered.halt();
        },
        Trapped::User(entry) => {
            let (bases, exchanged) = (entered.bases(), entered.exchanged_base());
            // SAFETY: the word is zero until `first_program` writes
            // the address of this core's `Local` there, which lies
            // in the core's own pages for good, and it leaves for
            // the program at once: nothing else names it from then
            // on.
            let why = match unsafe { entered.kept::<Local>(own, frame) } {
                // The state is this core's only if the stack the
                // entry is on says the same core: nothing else
                // chooses it (the review's point on 5c74a9c).
                Some(local) if Some(local.number) != number => {
                    "an entry found the state of another core"
                }
                Some(local) => {
                    serial.in_turn(stopping(), local.number);
                    match from_program(local, frame, entry, bases, exchanged, &mut serial) {
                        Ok(()) => return,
                        Err(why) => why,
                    }
                }
                None => "entry from user mode before there is any",
            };
            // The stop may be this core's already: a lock it did
            // not get says so before it comes here.
            claim_stop(&mut serial, number);
            trap::stop(frame, told, &mut serial, why);
            stop(&mut entered, &mut serial)
        }
    }
}

/// [`user`], as a function of its own in the image: an entry from a
/// program is always on its core's call stack (the entry code moves
/// there what an interrupt stack took while a program ran), and the
/// check of stack depths counts what is below here against that
/// stack and everything else in `columen_trap` against the smallest
/// stack an entry can be on (`scripts/columen-frames.py`).
#[inline(never)]
fn from_program(
    local: &mut Local,
    frame: &mut Frame,
    entry: Entry,
    bases: (u64, u64),
    exchanged: u64,
    serial: &mut Serial<Io>,
) -> Result<(), &'static str> {
    user(local, frame, entry, bases, exchanged, serial)
}

/// What only a test image's kernel does for its first program
/// (`columen_abi::test_image`): it says the program's lines, and has
/// it go on after a fault the program said it would make.
#[cfg(feature = "test")]
mod test {
    use super::Hw;
    use columen_abi::test_image::{
        EVENTS, EXPECT, MEASURE, NO_SUCH_TRAP, OUTSIDE, SAY, SAY_BYTES, START,
    };
    use columen_abi::x86_64::{Register, CAPABILITY, FAULT, SAY as SAID_IN, TRAP, WORDS};
    use columen_arch_x86_64::Io;
    use columen_core::{Kernel, Mem, SlotName};
    use columen_hal::uart::{Log, Serial};
    use columen_hal::x86_64::descriptors::flag;
    use columen_hal::x86_64::registers::Registers;
    use columen_kernel::call::Why;
    use columen_kernel::given;

    fn register(r: &Registers, which: Register) -> u64 {
        r.general
            .get(usize::from(which.raw()))
            .copied()
            .unwrap_or(0)
    }

    /// A thread the program asked to have started
    /// (`columen_abi::test_image::START`).
    #[derive(Clone, Copy)]
    pub struct Asked {
        pub thread: SlotName,
        pub begins: u64,
        pub stack: u64,
    }

    /// Lengths of time, in counts of the time counter: how many, the
    /// longest, and how many there were of each size (the number of
    /// binary digits a length has).
    #[derive(Clone, Copy)]
    pub struct Lengths {
        count: u64,
        longest: u64,
        sizes: [u32; 48],
    }

    impl Lengths {
        const NONE: Self = Self {
            count: 0,
            longest: 0,
            sizes: [0; 48],
        };

        pub fn add(&mut self, counts: u64) {
            self.count = self.count.saturating_add(1);
            self.longest = self.longest.max(counts);
            let digits = 64u32.saturating_sub(counts.leading_zeros());
            let size = usize::try_from(digits).unwrap_or(usize::MAX);
            let last = self.sizes.len().saturating_sub(1);
            if let Some(n) = self.sizes.get_mut(size.min(last)) {
                *n = n.saturating_add(1);
            }
        }

        /// The least power of two that half of the lengths are
        /// under; nought where there are none.
        fn half_under(&self) -> u64 {
            let mut seen = 0u64;
            for (digits, n) in (0u32..).zip(self.sizes) {
                seen = seen.saturating_add(u64::from(n));
                if self.count != 0 && seen.saturating_mul(2) >= self.count {
                    return 1u64.checked_shl(digits).unwrap_or(u64::MAX);
                }
            }
            0
        }

        fn summed(&self) -> Summed {
            Summed {
                count: self.count,
                longest: self.longest,
                half_under: self.half_under(),
            }
        }
    }

    /// What is said of some lengths of time.
    #[derive(Clone, Copy)]
    pub struct Summed {
        count: u64,
        longest: u64,
        half_under: u64,
    }

    /// What a test image measures of the kernel's lock
    /// (`columen_abi::test_image::MEASURE`): how long it was held
    /// for one interrupt of a device, and how long one entry from a
    /// program waited for it. And of the hold for an interrupt, the
    /// part before the kernel proper was asked and the part it took
    /// to answer; the rest is the way out.
    #[derive(Clone, Copy)]
    pub struct Measured {
        pub held: Lengths,
        pub waited: Lengths,
        pub before: Lengths,
        pub inside: Lengths,
        /// Of the answer: writing interrupt table entries, and
        /// telling the IOMMUs to forget them.
        pub set: Lengths,
        pub forgot: Lengths,
    }

    impl Measured {
        pub const NONE: Self = Self {
            held: Lengths::NONE,
            waited: Lengths::NONE,
            before: Lengths::NONE,
            inside: Lengths::NONE,
            set: Lengths::NONE,
            forgot: Lengths::NONE,
        };

        /// What is said of it, and nothing measured any more.
        pub fn take(&mut self) -> [Summed; 6] {
            let summed = [
                self.held.summed(),
                self.waited.summed(),
                self.before.summed(),
                self.inside.summed(),
                self.set.summed(),
                self.forgot.summed(),
            ];
            *self = Self::NONE;
            summed
        }
    }

    /// Say what was measured, if the program asked. Never with the
    /// kernel's lock, as [`say`].
    pub fn tell(
        measured: &mut Option<[Summed; 6]>,
        spent: Option<Spent>,
        rate: Option<u64>,
        serial: &mut Serial<Io>,
    ) {
        let Some([held, waited, before, inside, set, forgot]) = measured.take() else {
            return;
        };
        if let Some(spent) = spent {
            serial.text("columen: TEST measured: on core ");
            serial.decimal(u64::from(spent.core));
            serial.text(" the kernel has spent ");
            serial.decimal(spent.all);
            serial.text(" counts on interrupts, ");
            serial.decimal(spent.handlers);
            serial.text(" of them on those of its ");
            serial.decimal(u64::from(spent.bound));
            serial.text(" handlers\n");
        }
        let texts = [
            (
                "columen: TEST measured: ",
                " interrupts of devices, the lock held for one at most ",
            ),
            (
                "columen: TEST measured: ",
                " entries from programs, one waited for the lock at most ",
            ),
            (
                "columen: TEST measured: of ",
                " such holds, before the kernel proper was asked at most ",
            ),
            (
                "columen: TEST measured: of ",
                " such holds, in its answer at most ",
            ),
            (
                "columen: TEST measured: of ",
                " such holds, in the answer on writing interrupt table entries at most ",
            ),
            (
                "columen: TEST measured: of ",
                " such holds, in the answer on telling the IOMMUs to forget them at most ",
            ),
        ];
        for ((first, what), of) in texts
            .into_iter()
            .zip([held, waited, before, inside, set, forgot])
        {
            serial.text(first);
            serial.decimal(of.count);
            serial.text(what);
            serial.decimal(of.longest);
            serial.text(" counts, half of them under ");
            serial.decimal(of.half_under);
            serial.text("\n");
        }
        serial.text("columen: TEST measured: the time counter makes ");
        serial.decimal(rate.unwrap_or(0));
        serial.text(" counts a second\n");
    }

    /// What the kernel counts as spent on interrupts, on the first
    /// core that has a vector bound to a handler: on all of them, and
    /// on those of its handlers.
    #[derive(Clone, Copy)]
    pub struct Spent {
        core: u32,
        all: u64,
        handlers: u64,
        bound: u32,
    }

    /// Read with the kernel's lock; `None` where no core has a
    /// handler or a word does not read.
    pub fn spent<M: columen_core::Mem>(k: &columen_core::Kernel<M>, cores: u32) -> Option<Spent> {
        (0..cores).find_map(|core| {
            let (handlers, bound) =
                (0..k.handler_vectors()).try_fold((0u64, 0u32), |(sum, n), vector| {
                    Some(match k.handler_spent(core, vector).ok()? {
                        Some(counts) => (sum.checked_add(counts)?, n.checked_add(1)?),
                        None => (sum, n),
                    })
                })?;
            (bound != 0).then_some(())?;
            Some(Spent {
                core,
                all: k.interrupts_spent(core).ok()?,
                handlers,
                bound,
            })
        })
    }

    /// A line the program said, until it is written.
    #[derive(Clone, Copy)]
    pub struct Said {
        line: [u8; 48],
        used: usize,
    }

    /// Write the line that is kept, if one is. Never with the
    /// kernel's lock: the serial line is slow, and under a hypervisor
    /// every byte is a way out of the guest. It goes out whole, as
    /// every line does.
    pub fn say(said: &mut Option<Said>, serial: &mut Serial<Io>) {
        let Some(said) = said.take() else {
            return;
        };
        let text = said
            .line
            .get(..said.used)
            .and_then(|said| core::str::from_utf8(said).ok())
            .unwrap_or("?");
        serial.text("COLUMEN-TEST ");
        serial.text(text);
        serial.text("\n");
    }

    /// A trap whose number the ABI does not know. Whether it is one
    /// of the test image's.
    ///
    /// `EXPECT` is answered only for an address in `code`, the part
    /// of the program's own image that is run: the kernel sends a
    /// program nowhere else, whatever the program asks. Any other
    /// address is a trap number that is none.
    pub fn call<M: Mem>(
        k: &Kernel<M>,
        r: &Registers,
        said: &mut Option<Said>,
        expected: &mut Option<u64>,
        asked: &mut Option<Asked>,
        (looks, measures): (&mut bool, &mut bool),
        code: (u64, u64),
    ) -> bool {
        match register(r, TRAP) {
            MEASURE => {
                // Taken when the call is, with the lock; said when
                // the lock is given back.
                *measures = true;
                true
            }
            EVENTS => {
                // Done when the call is, by the core that made it:
                // the answer goes into the registers it leaves with.
                *looks = true;
                true
            }
            SAY => {
                // The program's bytes are a program's: as many as a
                // line has at most, and nothing but plain text.
                let mut line = [b'?'; 48];
                let count = register(r, CAPABILITY).min(SAY_BYTES);
                let bytes = SAID_IN
                    .iter()
                    .flat_map(|which| register(r, *which).to_le_bytes());
                let mut used = 0usize;
                for (place, byte) in line
                    .iter_mut()
                    .zip(bytes)
                    .take(usize::try_from(count).unwrap_or(0))
                {
                    if (0x20..0x7f).contains(&byte) {
                        *place = byte;
                    }
                    used = used.saturating_add(1);
                }
                // Kept, and written by the core once it has given
                // the lock back. One call says one line; a line
                // still kept is a call the kernel made twice.
                if said.is_some() {
                    return false;
                }
                *said = Some(Said { line, used });
                true
            }
            EXPECT => {
                let at = register(r, CAPABILITY);
                if !(code.0..code.1).contains(&at) {
                    return false;
                }
                *expected = Some(at);
                true
            }
            START => {
                // The slot is looked up here, within the call, as
                // the caller reaches it; the rest is done when the
                // call is, by the core that made it.
                let word = |n: usize| WORDS.get(n).map_or(0, |which| register(r, *which));
                let Some(thread) = given::named(k, r) else {
                    return false;
                };
                // As for `EXPECT`: a program is sent only into its
                // own code.
                if !(code.0..code.1).contains(&word(0)) {
                    return false;
                }
                *asked = Some(Asked {
                    thread,
                    begins: word(0),
                    stack: word(1),
                });
                true
            }
            _ => false,
        }
    }

    /// What a look at the units' logs found, into the registers of
    /// the program that asked (`columen_abi::test_image::EVENTS`).
    pub fn looked(r: &mut Registers, count: u32, last: Option<columen_hal::x86_64::amdvi::Event>) {
        let (code, device, address) = last.map_or((0, 0, 0), |e| {
            (u64::from(e.code), u64::from(e.device), e.address)
        });
        let [first, second, third, ..] = WORDS;
        let answers = [
            (TRAP, u64::from(count)),
            (first, code),
            (second, device),
            (third, address),
        ];
        for (which, value) in answers {
            if let Some(word) = r.general.get_mut(usize::from(which.raw())) {
                *word = value;
            }
        }
    }

    /// The program's fault: if it said it would make one, it goes on
    /// where it said, with what happened in its registers. Once: what
    /// it said is taken here, and the fault after that stops the
    /// machine unless the program said so again. Only a fault of the
    /// program's comes here (`user`); the kernel's own stop at the
    /// trap handler, in a test image as in any.
    pub fn resume(hw: &mut Hw, expected: &mut Option<u64>, why: Why) -> bool {
        let (Some(at), Some(r)) = (expected.take(), hw.registers_mut()) else {
            return false;
        };
        let said = match why {
            Why::Processor {
                vector,
                error,
                address,
            } => [vector, error, address],
            Why::TrapOutsideTrapPage => [OUTSIDE, r.flags, 0],
            Why::NoSuchTrap(_) => [NO_SUCH_TRAP, r.flags, 0],
        };
        for (which, value) in FAULT.iter().zip(said) {
            if let Some(word) = r.general.get_mut(usize::from(which.raw())) {
                *word = value;
            }
        }
        r.instruction = at;
        // Its own single step is over.
        r.flags &= !flag::TRAP;
        true
    }
}

/// The kernel has no panic paths of its own (the workspace's lints);
/// what remains is a failed check of a debug build. Nothing can be
/// said safely from here, so the core spins.
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
