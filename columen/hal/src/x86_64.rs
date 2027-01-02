//! What an x86-64 processor is told: the kernel's requests
//! ([`columen_core::Hardware`]) turned into the processor's
//! primitives ([`Cpu`]).
//!
//! One [`Machine`] for each core, used only on that core and only
//! with the kernel's lock held. The choices are those of the hardware
//! layer design, §3 and §7:
//!
//! - No tags on translations. A load of the root register forgets
//!   everything that is not the kernel's, so nothing of one address
//!   space is ever used in another, and "forget this address space" is
//!   the same load again.
//! - An idle core has the kernel's own top table loaded, which maps
//!   nothing of any cell.
//! - A top table is loaded only if it has the kernel's half in it.
//!   Without it the next interrupt would find no handler.
//! - Floating-point and vector registers are saved and restored
//!   whole, at once, with one mask for every save and restore.
//! - Before a core runs in another address space than the last, what
//!   its branch predictors learned is thrown away.
//!
//! The trait's methods cannot fail and nothing here panics. A request
//! that cannot be right (another core's, a table without the kernel's
//! half, an object that does not read as one) leaves the core in the
//! safe state, the kernel's own table, and is remembered:
//! [`Machine::broken`] is what the entry code asks after every call
//! into the kernel, to stop the machine.

pub mod alike;
pub mod amdvi;
pub mod apic;
pub mod common;
pub mod descriptors;
pub mod extended;
pub mod features;
pub mod ioapic;
pub mod iommu;
pub mod legacy;
pub mod paging;
pub mod ports;
pub mod registers;
pub mod start;
pub mod stopping;
pub mod syscall;

use crate::x86_64::descriptors::Frame;
use crate::x86_64::iommu::Noted;
use crate::x86_64::ports::Kept;
use crate::x86_64::registers::Registers;
use columen_abi::ports::Width;
use columen_core::{
    Answered, GroupSet, Hardware, Header, Mem, Phys, MAX_CORES, MOST_GROUPS, THREAD_EXTENDED,
};

/// How deep a DMA domain's tables are: its top table is always the
/// top level, and its addresses are [`columen_core::DMA_BITS`] wide.
const DMA_LEVELS: u8 = 4;
const _: () = assert!(columen_core::DMA_BITS == 12 + 9 * 4);

/// The address of a top table that has the kernel's half. Only this
/// module makes one, so no other table can be loaded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TopTable(u64);

impl TopTable {
    /// The address, for the root register.
    #[must_use]
    pub const fn address(self) -> u64 {
        self.0
    }
}

/// Model-specific registers this module writes.
pub mod msr {
    /// Commands to the branch predictors.
    pub const PREDICTOR_COMMAND: u32 = 0x49;
    /// In it: throw away what the indirect branch predictor learned.
    pub const BARRIER: u64 = 1;
    /// The interrupt command register of the local interrupt
    /// controller in its x2APIC mode: the target in the upper half,
    /// the vector in the lowest byte, everything between zero (a
    /// fixed interrupt to one processor).
    pub const INTERRUPT_COMMAND: u32 = 0x830;
}

/// The interrupt vector that asks a core to serve the records that
/// wait for it.
pub const SERVE_VECTOR: u8 = 0xf0;

/// The interrupt vector of a core's own timer. Of the same priority
/// as [`SERVE_VECTOR`], and above every vector of a device: a core
/// takes neither while the other is in service.
pub const TIMER_VECTOR: u8 = 0xf1;
const _: () = assert!(TIMER_VECTOR / 16 == SERVE_VECTOR / 16 && TIMER_VECTOR != SERVE_VECTOR);

/// The first vector of a core that a device's interrupt can be sent
/// to: above the processor's own 32 and the 16 the old interrupt
/// controllers' lines would arrive at.
pub const FIRST_HANDLER_VECTOR: u8 = 0x30;
/// How many vectors of each core are for devices: the kernel
/// proper's vector `n` of a core is the processor's vector
/// [`FIRST_HANDLER_VECTOR`]` + n`. They end below the kernel's own
/// (`0xf0` and above).
pub const HANDLER_VECTORS: u8 = columen_core::MOST_VECTORS;
const _: () = assert!(HANDLER_VECTORS == 128 && FIRST_HANDLER_VECTOR == 0x30);

/// The vector of the IOMMUs' own interrupt, for what they have written
/// to their logs (kernel spec §7.5): the one after those of the
/// handlers, so that a core that waits finds it as it finds theirs
/// ([`Machine::in_service`]), after every one of them.
pub const UNITS_VECTOR: u8 = FIRST_HANDLER_VECTOR + HANDLER_VECTORS;
/// Its number, counted as the handlers' are.
pub const UNITS: u8 = HANDLER_VECTORS;
const _: () = assert!(UNITS_VECTOR < SERVE_VECTOR && UNITS_VECTOR / 32 == (UNITS_VECTOR - 1) / 32);

/// The number of a vector something of the machine's interrupts at:
/// a handler's, or [`UNITS`].
#[must_use]
pub fn outside_vector(vector: u64) -> Option<u8> {
    match vector == u64::from(UNITS_VECTOR) {
        true => Some(UNITS),
        false => handler_vector(vector),
    }
}

/// The kernel proper's number of a vector for devices, if the
/// processor's vector is one.
#[must_use]
pub fn handler_vector(vector: u64) -> Option<u8> {
    u8::try_from(vector)
        .ok()
        .and_then(|v| v.checked_sub(FIRST_HANDLER_VECTOR))
        .filter(|n| *n < HANDLER_VECTORS)
}

/// A range is forgotten page by page up to this many pages, as a
/// power of two; a larger one by loading the root again.
pub const MOST_PAGES_BITS: u8 = 5;

/// The processor's primitives: one instruction each, and no decision.
/// The architecture crate implements them with the instructions, the
/// tests with a recorder.
pub trait Cpu {
    /// Load the root register.
    fn write_root(&mut self, table: TopTable);
    /// What the root register holds.
    fn read_root(&self) -> u64;
    /// Forget the translation of the page at this address (`invlpg`).
    fn forget_page(&mut self, vaddr: u64);
    /// Write a model-specific register.
    fn write_msr(&mut self, msr: u32, value: u64);
    /// Read one. The machine asks only for the registers of the
    /// interrupt controller that say what is in service, for the
    /// deadline of its timer, and for [`COUNTER_ADJUST`] where it was told the processor has it.
    fn read_msr(&self, msr: u32) -> u64;
    /// The processor's count of time (`rdtsc`).
    fn time(&self) -> u64;
    /// Save the extended registers named by `mask` into the area at
    /// this physical address (`xsaves`).
    fn save(&mut self, area: u64, mask: u64);
    /// Load them from there (`xrstors`). `false` if the processor
    /// refused what is there: then nothing was loaded.
    fn restore(&mut self, area: u64, mask: u64) -> bool;
    /// Overwrite the return predictor's stack.
    fn fill_return_stack(&mut self);
    /// Read a word of the hardware layer's own memory.
    fn load_word(&self, at: u64) -> u64;
    /// Write one.
    fn store_word(&mut self, at: u64, word: u64);
    /// Read four bytes of configuration space at a physical address
    /// that is a multiple of 4, through the kernel's device region.
    /// The machine asks only for addresses the boot kept for it,
    /// which the boot read there itself.
    fn load_config(&self, at: u64) -> u32;
    /// Read the register at `offset` of the IOMMU whose registers
    /// begin at `unit`, through the kernel's device region. All ones
    /// for an offset that is no register's.
    fn load_register(&self, unit: u64, offset: u64) -> u64;
    /// Write one; nothing for an offset that is no register's.
    fn store_register(&mut self, unit: u64, offset: u64, word: u64);
    /// Read this many bytes at an I/O port (`in`). The machine asks
    /// only for ports the kernel does not keep.
    fn port_in(&mut self, port: u16, width: Width) -> u32;
    /// Write them (`out`), likewise: the low bytes of `value`.
    fn port_out(&mut self, port: u16, width: Width, value: u32);
}

/// A processor's memory and registers as an IOMMU is driven through
/// them.
struct Through<'a, C>(&'a mut C);

impl<C: Cpu> iommu::Io for Through<'_, C> {
    fn load(&self, at: u64) -> u64 {
        self.0.load_word(at)
    }
    fn store(&mut self, at: u64, word: u64) {
        self.0.store_word(at, word);
    }
    fn register(&self, unit: u64, offset: u64) -> Option<u64> {
        Some(self.0.load_register(unit, offset))
    }
    fn set_register(&mut self, unit: u64, offset: u64, word: u64) -> bool {
        self.0.store_register(unit, offset, word);
        true
    }
}

/// Why a machine can no longer be trusted. Each stops it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Broken {
    /// Asked to act for a core other than its own, or to interrupt a
    /// core there is none of.
    WrongCore,
    /// Asked to load a top table that has not the kernel's half.
    NoKernelHalf,
    /// An object did not read as one.
    BadObject,
    /// The IOMMU did not take commands in the time it has.
    CommandsFull,
    /// The processor refused the kernel's own area with the state a
    /// thread starts in.
    NoFirstState,
    /// An IOMMU's log says a fault of the unit's own: what it reads
    /// of the kernel's tables or commands it could not take, or the
    /// machine is faulty.
    UnitFault,
    /// An IOMMU's log could not be read or, once full, started
    /// again.
    EventLog,
    /// What is added to this processor's time counter is not what
    /// it was when the core started: the counter was written
    /// ([`Machine::counter_stands`]).
    CounterMoved,
}

/// The register that holds what was added to the processor's time
/// counter since its reset (`IA32_TSC_ADJUST`): a write of the
/// counter moves it by as much, and a write of it moves the counter.
pub const COUNTER_ADJUST: u32 = 0x3b;

/// Why a core cannot leave for a thread ([`Machine::depart`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Depart {
    /// The processor refused this thread's saved extended registers
    /// and nobody has taken that up.
    State(Header),
    /// The registers are none a thread may leave with.
    Registers(registers::Refused),
    /// The thread does not read as an object.
    BadObject,
}

pub use crate::x86_64::iommu::Unit;

/// The most IOMMUs, as the firmware tables' reader allows.
pub const MAX_UNITS: usize = crate::acpi::MAX_IOMMUS;

pub use crate::x86_64::iommu::COMMAND_SPINS;

/// What a machine is made from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Setup<'a> {
    /// Which core this is.
    pub core: u32,
    /// Every core's number at the interrupt controller, by core.
    pub cores: &'a [u32],
    /// The kernel's own top table.
    pub kernel_root: u64,
    /// Every extended register the kernel has enabled: the one mask.
    pub mask: u64,
    /// An area of the kernel's own with the state a thread starts in.
    pub fresh: u64,
    /// Where in a saved area the word is that is zero only if
    /// nothing was ever saved there
    /// ([`crate::x86_64::extended::State::saved_word`]).
    pub saved_word: u64,
    /// Whether the processor has the command that makes the indirect
    /// branch predictor forget ([`crate::x86_64::features::Feature::Barrier`]).
    /// `false` only in a build for an emulator that lacks it and
    /// predicts nothing.
    pub barrier: bool,
    /// The IOMMUs.
    pub units: &'a [Unit],
    /// Where the device functions behind them are kept, a word each
    /// ([`iommu::Function::word`]), and how many words. `None` where
    /// no group of devices is ever attached to a domain.
    pub functions: Option<(u64, u32)>,
    /// Where what is read again of a group's path is kept, two words
    /// each ([`crate::pci::Watch::words`]), and how many. `None`
    /// where no group is ever attached.
    pub watches: Option<(u64, u32)>,
    /// Where the groups' interrupt tables are
    /// ([`iommu::interrupt_table`]). `None` where no device's
    /// interrupt is ever delivered: the kernel is then given no
    /// vectors for handlers.
    pub interrupts: Option<core::num::NonZeroU64>,
    /// How fast the cores' timers count down against the time stamp
    /// counter ([`crate::x86_64::apic::once_rate`]), on a processor whose
    /// timer cannot be set by a count of that counter. `None` where
    /// it can ([`crate::x86_64::features::Feature::TscDeadline`]).
    pub once: Option<core::num::NonZeroU64>,
    /// The least time ahead for which a core's timer is ever set, in
    /// counts of the time counter: longer than the core takes from
    /// that write to the program's first instruction
    /// ([`Machine::leaves`]).
    pub least: u64,
    /// The I/O ports the kernel keeps for itself.
    pub ports: Kept,
}

/// What a core's timer is set for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Timer {
    /// Nothing: nought was written.
    Off,
    /// The kernel asked for this, or for nothing, and it is not
    /// written yet: it is as the core leaves ([`Machine::leaves`]).
    Asked(Option<u64>),
    /// The count the kernel asked for, and the one that was written,
    /// which is that or a later one.
    Set(u64, u64),
    /// The count the kernel asked for, which is as good as here, and
    /// an interrupt of an earlier setting waits already: it does for
    /// this one, and nought was written.
    Waits(u64),
}

/// One core's hardware, as the kernel sees it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Machine<C> {
    cpu: C,
    core: u32,
    count: u32,
    cores: [u32; 64],
    kernel_root: TopTable,
    mask: u64,
    fresh: u64,
    saved_word: u64,
    barrier: bool,
    /// The thread whose saved registers the processor refused, until
    /// somebody asks.
    refused: Option<Header>,
    /// The general registers of the thread that last entered the
    /// kernel on this core, while they are nowhere else: not yet
    /// written to its thread, not yet loaded for it to go on.
    general: Option<Registers>,
    units: [Option<Unit>; MAX_UNITS],
    /// The table in the root register, if a cell's.
    loaded: Option<TopTable>,
    /// The table whose address space the predictors last learned
    /// from, by address and birth stamp; `None` once anything was
    /// forgotten of any whole space, since the table may then be
    /// another space's.
    learned: Option<(u64, u64)>,
    /// The highest number a wait was queued with.
    asked: u64,
    functions: Option<(u64, u32)>,
    watches: Option<(u64, u32)>,
    interrupts: Option<core::num::NonZeroU64>,
    once: Option<core::num::NonZeroU64>,
    least: u64,
    timer: Timer,
    /// See [`Self::taken_back`].
    taken_back: u64,
    ports: Kept,
    /// See [`Self::kept_asked`].
    kept_asked: u64,
    /// What is added to the processor's count of time to make the
    /// kernel's: nought until the counter has begun again below
    /// what the kernel had counted (kernel design §8.1; review
    /// finding C-T-8). It never falls.
    offset: u64,
    /// What [`COUNTER_ADJUST`] held when the core started, where
    /// the processor has the register.
    adjust: Option<u64>,
    broken: Option<Broken>,
    /// Counts of the time counter spent writing interrupt table
    /// entries, and telling the IOMMUs to forget them: a test image
    /// reads and clears them.
    #[cfg(feature = "measure")]
    told: [u64; 2],
    /// How the calls and answers of messages were made, by a place
    /// the entry code gives each way: a test image reads and clears
    /// them.
    #[cfg(feature = "measure")]
    ways: [u64; WAYS],
    /// What this core did with its timer last (review finding
    /// C-T-20): a test image keeps it when an interrupt came early.
    #[cfg(feature = "measure")]
    doings: Doings,
}

/// The last things a core did with its timer: the count of time then,
/// and the count the timer was set for (0 for none), or
/// [`Doings::HANDLED`] for an interrupt that was handled, or
/// [`Doings::FIRED`] if that was the timer's. The time has
/// [`Doings::WAITS`] in it if another of the timer's waited then. Few and small: the machine is built on a kernel stack.
#[cfg(feature = "measure")]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Doings {
    /// The oldest is at `next`, or at the beginning.
    pub last: [(u64, u64); 14],
    /// Where the next goes.
    pub next: usize,
}

#[cfg(feature = "measure")]
impl Doings {
    /// An interrupt was handled, not the timer's.
    pub const HANDLED: u64 = u64::MAX;
    /// The timer's interrupt was handled.
    pub const FIRED: u64 = u64::MAX - 1;
    /// Added to the time: an interrupt of the timer waited.
    pub const WAITS: u64 = 1 << 63;

    fn add(&mut self, now: u64, at: u64) {
        let place = if self.next < self.last.len() {
            self.next
        } else {
            0
        };
        if let Some(to) = self.last.get_mut(place) {
            *to = (now, at);
        }
        self.next = place.wrapping_add(1);
    }
}

/// How many ways [`Machine::went`] tells apart.
#[cfg(feature = "measure")]
pub const WAYS: usize = 10;

impl<C: Cpu> Machine<C> {
    /// A machine for one core. `None` if the core is not one of
    /// `cores`, there are more cores or IOMMUs than the kernel knows,
    /// or the kernel's table is not a page's address. Nothing is told
    /// to the processor yet.
    #[must_use]
    pub fn new(cpu: C, setup: &Setup<'_>) -> Option<Machine<C>> {
        let count = u32::try_from(setup.cores.len()).ok()?;
        if setup.core >= count || setup.kernel_root & 0xfff != 0 {
            return None;
        }
        let mut cores = [0u32; 64];
        if setup.cores.len() > usize::from(MAX_CORES) {
            return None;
        }
        for (to, from) in cores.iter_mut().zip(setup.cores) {
            *to = *from;
        }
        let mut units = [None; MAX_UNITS];
        if setup.units.len() > units.len() {
            return None;
        }
        for (to, from) in units.iter_mut().zip(setup.units) {
            *to = Some(*from);
        }
        Some(Machine {
            cpu,
            core: setup.core,
            count,
            cores,
            kernel_root: TopTable(setup.kernel_root),
            mask: setup.mask,
            fresh: setup.fresh,
            saved_word: setup.saved_word,
            barrier: setup.barrier,
            refused: None,
            general: None,
            units,
            loaded: None,
            learned: None,
            asked: 0,
            functions: setup.functions,
            watches: setup.watches,
            interrupts: setup.interrupts,
            once: setup.once,
            least: setup.least,
            timer: Timer::Off,
            taken_back: 0,
            ports: setup.ports,
            kept_asked: 0,
            offset: 0,
            adjust: None,
            broken: None,
            #[cfg(feature = "measure")]
            told: [0; 2],
            #[cfg(feature = "measure")]
            ways: [0; WAYS],
            #[cfg(feature = "measure")]
            doings: Doings::default(),
        })
    }

    /// What went wrong, if anything did. Asked after every call into
    /// the kernel; anything but `None` stops the machine.
    #[must_use]
    pub const fn broken(&self) -> Option<Broken> {
        self.broken
    }

    /// How often an interrupt of this core's timer waited and was gone
    /// without having been taken: none on a processor, so a host took
    /// it back. Each time the timer was set again (review finding
    /// C-B-16).
    #[must_use]
    pub const fn taken_back(&self) -> u64 {
        self.taken_back
    }

    /// Read `width` bytes at the I/O port `port` and those after it,
    /// or nothing where the kernel keeps one of them for itself. Made
    /// only for a capability whose range they are all in, with the
    /// kernel's lock held, so that none is still to come when a revoke
    /// of that capability has returned.
    pub fn port_read(&mut self, port: u16, width: Width) -> Option<u32> {
        self.reachable(port, width)
            .then(|| self.cpu.port_in(port, width))
    }

    /// Write them, likewise; `false` where one is kept.
    pub fn port_write(&mut self, port: u16, width: Width, value: u32) -> bool {
        let reachable = self.reachable(port, width);
        if reachable {
            self.cpu.port_out(port, width, value);
        }
        reachable
    }

    fn reachable(&mut self, port: u16, width: Width) -> bool {
        let kept = self.ports.touches(port, width);
        self.kept_asked = self.kept_asked.saturating_add(u64::from(kept));
        !kept
    }

    /// How often a program asked, on this core, for a port the kernel
    /// keeps, through a capability whose range it is in: whoever hands
    /// out ranges gave one that was too wide.
    #[must_use]
    pub const fn kept_asked(&self) -> u64 {
        self.kept_asked
    }

    /// The processor, for the tests to look at.
    #[must_use]
    pub const fn cpu(&self) -> &C {
        &self.cpu
    }

    /// The processor, for the entry code.
    pub fn cpu_mut(&mut self) -> &mut C {
        &mut self.cpu
    }

    fn fail(&mut self, why: Broken) {
        if self.broken.is_none() {
            self.broken = Some(why);
        }
    }

    /// Whether the request is for this core.
    fn own(&mut self, core: u32) -> bool {
        if core != self.core {
            self.fail(Broken::WrongCore);
        }
        core == self.core
    }

    fn reload(&mut self) {
        let table = self.loaded.unwrap_or(self.kernel_root);
        self.cpu.write_root(table);
    }

    fn kernel_only(&mut self) {
        self.loaded = None;
        self.cpu.write_root(self.kernel_root);
    }

    /// Whether this core has what the kernel wrote down for it: the
    /// top table of what it runs, and its timer set for the count
    /// that is kept, or fired since. No sweep of the memory sees that.
    /// A timer that counts down says nothing of the count that was
    /// meant.
    ///
    /// # Errors
    /// What it has otherwise.
    pub fn agrees<M: Mem>(&self, kernel: &columen_core::Kernel<M>) -> Result<(), &'static str> {
        const LOST: &str = "the kernel does not know what this core runs";
        const OTHER: &str = "this core's timer is set for another count than the kernel wrote down";
        let root = kernel.loaded_root(self.core).map_err(|_| LOST)?;
        if root.is_some_and(|root| root.raw() != self.cpu.read_root()) {
            return Err("this core has another top table than the kernel wrote down");
        }
        if self.once.is_some() {
            return Ok(());
        }
        let set = self.cpu.read_msr(crate::x86_64::apic::msr::DEADLINE);
        let at = match (kernel.armed(self.core).map_err(|_| LOST)?, self.timer) {
            (None, Timer::Off) if set == 0 => return Ok(()),
            (Some(asked), Timer::Set(meant, at)) if asked == meant => at,
            (Some(asked), Timer::Waits(meant)) if asked == meant && set == 0 => {
                use crate::x86_64::apic::msr::{IN_SERVICE, REQUESTED};
                if self.timer_bit(REQUESTED) || self.timer_bit(IN_SERVICE) {
                    return Ok(());
                }
                return Err("an interrupt of this core's timer waited and is gone");
            }
            (_, Timer::Asked(_)) => return Err("this core left without setting its timer"),
            _ => return Err(OTHER),
        };
        // A hypervisor's may fire a little before its count; how early
        // is judged where the interrupt is taken.
        let fired =
            set == 0 && (self.time() >= at || self.timer_bit(crate::x86_64::apic::msr::REQUESTED));
        if !fired && set != at.saturating_sub(self.offset).max(1) {
            return Err(OTHER);
        }
        Ok(())
    }

    /// Load the state a thread starts in. If the processor refuses
    /// even that, the machine cannot run anybody.
    fn load_first(&mut self) {
        if !self.cpu.restore(self.fresh, self.mask) {
            self.fail(Broken::NoFirstState);
        }
    }

    /// The thread whose saved registers the processor refused at the
    /// last [`Hardware::load_registers`], once: it runs with the
    /// first state loaded, and must be stopped with a fault before
    /// it runs at all.
    pub fn refused(&mut self) -> Option<Header> {
        self.refused.take()
    }

    /// The core leaves the kernel, to a program or to wait: its timer
    /// is set for the count the kernel last asked for, or for
    /// [`Setup::least`] from now if that is later. This is the last
    /// thing before the program's registers are loaded. An interrupt
    /// for a count that passes on the way out waits there and is taken
    /// before the program's first instruction: a program whose budget
    /// is shorter than the way out would have its core again and again
    /// and never do anything (review finding C-B-16). What it runs
    /// beyond its budget is charged as ever: the kernel judges by the
    /// time it is entered at, not by the timer.
    pub fn leaves(&mut self) {
        let asked = match self.timer {
            Timer::Asked(asked) => asked,
            // One that waited and is gone without having been taken: a
            // host took it back. It is set again.
            Timer::Waits(asked) if !self.timer_bit(crate::x86_64::apic::msr::REQUESTED) => {
                self.taken_back = self.taken_back.saturating_add(1);
                Some(asked)
            }
            Timer::Off | Timer::Set(..) | Timer::Waits(_) => return,
        };
        // Before the time is read and the timer written: what comes
        // after is taken from the program.
        #[cfg(feature = "measure")]
        let waits = self.waits();
        let Some(asked) = asked else {
            self.timer = Timer::Off;
            self.write_timer(None);
            #[cfg(feature = "measure")]
            self.doings.add(self.time() | waits, 0);
            return;
        };
        let soonest = self.time().saturating_add(self.least);
        self.timer = Timer::Set(asked, asked.max(soonest));
        self.write_timer(Some(asked.max(soonest)));
        // After the write, and without a look at the time of its own:
        // what comes between the two is taken from the program.
        #[cfg(feature = "measure")]
        self.doings.add(
            soonest.saturating_sub(self.least) | waits,
            asked.max(soonest),
        );
        // An interrupt of the setting before may wait by now. The one
        // that is set here would come a moment after it, when the
        // kernel has asked for another count, and look early.
        if asked < soonest && self.timer_bit(crate::x86_64::apic::msr::REQUESTED) {
            self.write_timer(None);
            // A processor keeps the one that waits. Should a host take
            // it back with the setting, the setting is made again.
            if self.timer_bit(crate::x86_64::apic::msr::REQUESTED) {
                self.timer = Timer::Waits(asked);
            } else {
                self.taken_back = self.taken_back.saturating_add(1);
                self.write_timer(Some(soonest));
            }
        }
    }

    /// [`Doings::WAITS`] if an interrupt of the timer waits.
    #[cfg(feature = "measure")]
    fn waits(&self) -> u64 {
        if self.timer_bit(crate::x86_64::apic::msr::REQUESTED) {
            Doings::WAITS
        } else {
            0
        }
    }

    /// Write the timer: to interrupt when the kernel's count is `at`,
    /// or not at all.
    fn write_timer(&mut self, at: Option<u64>) {
        let Some(rate) = self.once else {
            // The processor compares its own counter: the kernel's
            // count less what the kernel adds. One that lies behind
            // the counter's beginning has passed; nought is never.
            self.cpu.write_msr(
                crate::x86_64::apic::msr::DEADLINE,
                at.map_or(0, |count| count.saturating_sub(self.offset).max(1)),
            );
            return;
        };
        // A timer that counts down: from as many of its counts as
        // lie between now and the count that is meant.
        let count = at.map_or(0, |count| {
            let ahead = count.saturating_sub(self.time());
            crate::x86_64::apic::once_count(rate, ahead)
        });
        self.cpu
            .write_msr(crate::x86_64::apic::msr::INITIAL, u64::from(count));
    }

    /// Tell the interrupt controller that the interrupt this core
    /// took was handled: it holds back every other of that priority
    /// or lower until then. For an interrupt taken while a program
    /// ran; one taken where the core waits is answered by the entry
    /// code's caller.
    pub fn handled(&mut self) {
        #[cfg(feature = "measure")]
        {
            let now = self.time() | self.waits();
            let which = if self.timer_fired() {
                Doings::FIRED
            } else {
                Doings::HANDLED
            };
            self.doings.add(now, which);
        }
        self.cpu.write_msr(crate::x86_64::apic::msr::END, 0);
    }

    /// The kernel's count of time now: the processor's counter and
    /// what is added to it ([`Machine::offset`]). It is what the
    /// kernel proper is told at each entry
    /// ([`columen_core::Kernel::advance`]), and what a deadline is a
    /// count of.
    #[must_use]
    pub fn time(&self) -> u64 {
        let counted = self.cpu.time();
        // The offset is raised only by what a counter lost, so the
        // sum is the time the machine ran: centuries from its end.
        debug_assert!(counted.checked_add(self.offset).is_some());
        counted.saturating_add(self.offset)
    }

    /// Keep what the processor's register for its counter's
    /// adjustment holds now, to see a later change
    /// ([`Machine::counter_stands`]). The caller has asked the
    /// processor whether it has the register (CPUID leaf 7, EBX
    /// bit 1): reading one that is not there is a fault. Called
    /// where a core starts, and again where its counter began anew.
    pub fn watch_counter(&mut self) {
        self.adjust = Some(self.cpu.read_msr(COUNTER_ADJUST));
    }

    /// Whether the counter's adjustment is watched on this core.
    #[must_use]
    pub const fn counter_watched(&self) -> bool {
        self.adjust.is_some()
    }

    /// Whether this processor's time counter is still the one the
    /// core started with: `false`, and the machine is broken, when
    /// what is added to it has changed (firmware, or anything else
    /// in ring 0, wrote the counter or the register). Asked before
    /// the kernel is told the time, so that a counter that stepped
    /// forward ends no wait early (review finding C-T-17). `true`
    /// where the register is not watched: a step is then seen only
    /// by another core, after the fact
    /// ([`columen_core::Kernel::went_back`]).
    pub fn counter_stands(&mut self) -> bool {
        match self.adjust {
            Some(kept) if self.cpu.read_msr(COUNTER_ADJUST) != kept => {
                self.broken = Some(Broken::CounterMoved);
                false
            }
            _ => self.broken != Some(Broken::CounterMoved),
        }
    }

    /// What this core adds to its processor's counter.
    #[must_use]
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// Add `offset` to the processor's counter from now on, for a
    /// counter that began again: every core of the machine is given
    /// the same, before any of them reads the time again. A lower
    /// one than the core has changes nothing: the kernel's time
    /// never goes back.
    pub fn set_offset(&mut self, offset: u64) {
        self.offset = self.offset.max(offset);
    }

    /// Whether this core has taken its timer's interrupt and not yet
    /// said it was handled. A core that waits takes it, returns to
    /// where it waited without telling the controller, and asks
    /// here once it has the kernel's lock. Asked before
    /// [`Machine::in_service`]: the timer's vector is above every
    /// device's, so [`Machine::handled`] answers for it first.
    #[must_use]
    pub fn timer_fired(&self) -> bool {
        self.timer_bit(crate::x86_64::apic::msr::IN_SERVICE)
    }

    /// The timer's vector in eight registers of a bit for each.
    fn timer_bit(&self, first: u32) -> bool {
        let register = first.saturating_add(u32::from(TIMER_VECTOR / 32));
        self.cpu.read_msr(register) >> (TIMER_VECTOR % 32) & 1 == 1
    }

    /// Send the interrupt that has a core look at its records, its
    /// queue and its timer to each core of the set.
    fn tell(&mut self, cores: u64) {
        if cores.checked_shr(self.count).unwrap_or(0) != 0 {
            self.fail(Broken::WrongCore);
        }
        for (core, id) in (0..self.count).zip(self.cores) {
            if cores.checked_shr(core).unwrap_or(0) & 1 == 1 {
                let target = u64::from(id).checked_shl(32).unwrap_or(0);
                self.cpu
                    .write_msr(msr::INTERRUPT_COMMAND, target | u64::from(SERVE_VECTOR));
            }
        }
    }

    /// The highest of the vectors for devices whose interrupt this
    /// core has taken and not yet said was handled, by the kernel
    /// proper's number. A core that waits takes such an interrupt,
    /// returns to where it waited without telling the controller,
    /// and asks here once it has the kernel's lock: the controller
    /// is the list, and holds back every other interrupt of that
    /// priority or lower until [`Machine::handled`], which answers
    /// for exactly this one as long as the kernel's own interrupts
    /// are answered where they are taken.
    #[must_use]
    pub fn in_service(&self) -> Option<u8> {
        let last = FIRST_HANDLER_VECTOR.saturating_add(HANDLER_VECTORS);
        let words = (FIRST_HANDLER_VECTOR / 32)..=(last / 32);
        for word in words.rev() {
            let register = crate::x86_64::apic::msr::IN_SERVICE.saturating_add(u32::from(word));
            // The low half is the register; nothing is in the high.
            let mut bits = self.cpu.read_msr(register) & 0xffff_ffff;
            while bits != 0 {
                let bit = 63u32.saturating_sub(bits.leading_zeros());
                let vector = u64::from(word)
                    .saturating_mul(32)
                    .saturating_add(u64::from(bit));
                if let Some(n) = outside_vector(vector) {
                    return Some(n);
                }
                bits &= !1u64.checked_shl(bit).unwrap_or(0);
            }
        }
        None
    }

    /// A thread entered the kernel on this core with these registers
    /// (the entry code's frame and the two bases). They are the
    /// machine's until the thread goes on with them ([`Self::depart`])
    /// or the kernel has them saved or dropped
    /// ([`Hardware::unload_registers`]).
    pub fn arrive(&mut self, registers: Registers) {
        self.general = Some(registers);
    }

    /// The registers of the thread that entered, to answer its call
    /// in. `None` once they were saved to the thread or dropped.
    pub fn registers_mut(&mut self) -> Option<&mut Registers> {
        self.general.as_mut()
    }

    /// What the entry code restores so that `thread`, which the core
    /// runs, goes on: the registers it entered with, as they are
    /// now, or those its thread keeps if it did not enter here since
    /// they were loaded. They stay the machine's, for the next entry
    /// to replace.
    ///
    /// # Errors
    /// The thread whose saved extended registers the processor
    /// refused and nobody took up ([`Self::refused`]): it must not
    /// run with another state than its own. Registers no thread may
    /// leave with (`registers::leave`). A thread that does not read
    /// as an object.
    pub fn depart<M: Mem>(&mut self, mem: &M, thread: Header) -> Result<Frame, Depart> {
        if let Some(refused) = self.refused {
            return Err(Depart::State(refused));
        }
        let registers = match self.general {
            Some(registers) => registers,
            None => {
                let area = registers::area(mem, thread).map_err(|_| Depart::BadObject)?;
                let mut words = [0u64; 20];
                for (i, word) in (0u64..).zip(words.iter_mut()) {
                    let at = area.word(i).ok_or(Depart::BadObject)?;
                    *word = self.cpu.load_word(at.raw());
                }
                let registers = registers::from_words(&words).ok_or(Depart::BadObject)?;
                self.general = Some(registers);
                registers
            }
        };
        registers::leave(&registers).map_err(Depart::Registers)
    }

    /// Where a thread's extended registers are kept.
    fn area<M: Mem>(mem: &M, thread: Header) -> Option<u64> {
        let area = thread.body(mem).ok()?.raw().checked_add(THREAD_EXTENDED)?;
        (area & 63 == 0).then_some(area)
    }

    /// Bring one IOMMU up: every device blocked, then the IOMMU on
    /// (hardware layer design §9). Returns whether its control
    /// register then reads as written; if not, the machine must not
    /// go on to run anything.
    pub fn start_iommu(&mut self, unit: &Unit) -> bool {
        iommu::start(&mut Through(&mut self.cpu), unit).is_ok()
    }

    /// The newest record number every IOMMU has answered: what the
    /// core that waits passes to the kernel. With no IOMMU nothing
    /// holds a device's translations, and everything asked is
    /// answered.
    #[must_use]
    pub fn answered(&self) -> u64 {
        self.units
            .iter()
            .flatten()
            .map(|unit| self.cpu.load_word(unit.answer))
            .fold(self.asked, u64::min)
    }

    fn command(&mut self, unit: Unit, command: amdvi::Command) {
        if iommu::command(&mut Through(&mut self.cpu), &unit, command).is_err() {
            self.fail(Broken::CommandsFull);
        }
    }

    /// Look at every unit's log (hardware layer design H5-10): at
    /// most `most` events of each are read, counted, noted for the
    /// group whose access was refused if somebody hears it, and
    /// handed to `said` with the unit's place. How many were
    /// read. An interrupt that was refused is counted and noted for
    /// nobody: the kernel refuses them itself. A fault of a unit's own breaks the machine; a device's
    /// refused access and a log that was full do not.
    ///
    /// The kernel looks whenever it queues a wait on the units, and
    /// a test image when its program asks.
    pub fn events(&mut self, most: u32, mut said: impl FnMut(u8, amdvi::Event)) -> u32 {
        let mut read = 0u32;
        let tables = self.interrupts.map(core::num::NonZeroU64::get);
        for (place, unit) in (0u8..).zip(self.units) {
            let Some(unit) = unit else { continue };
            let io = &mut Through(&mut self.cpu);
            match iommu::events(io, &unit, most, tables, |e| said(place, e)) {
                Ok(count) => read = read.saturating_add(count),
                Err(iommu::Refused::Fault(..)) => self.fail(Broken::UnitFault),
                Err(_) => self.fail(Broken::EventLog),
            }
        }
        read
    }

    /// What the units' logs have said since boot, all units together.
    #[must_use]
    pub fn seen(&self) -> iommu::Seen {
        let mut all = iommu::Seen::default();
        for unit in self.units.iter().flatten() {
            let one = iommu::Seen::read(unit, |at| self.cpu.load_word(at));
            all.refused = all.refused.saturating_add(one.refused);
            all.devices = all.devices.saturating_add(one.devices);
            all.unknown = all.unknown.saturating_add(one.unknown);
            all.overflows = all.overflows.saturating_add(one.overflows);
            all.waited = all.waited.saturating_add(one.waited);
        }
        all
    }

    /// The same command to every unit.
    fn command_all(&mut self, command: amdvi::Command) {
        for unit in self.units {
            let Some(unit) = unit else { continue };
            self.command(unit, command);
        }
    }

    /// Each group of a set, lowest first.
    fn each_group(groups: &GroupSet) -> impl Iterator<Item = u16> + '_ {
        (0..MOST_GROUPS).filter(|n| {
            groups
                .get(usize::from(*n / 64))
                .and_then(|word| word.checked_shr(u32::from(*n % 64)))
                .is_some_and(|bits| bits & 1 == 1)
        })
    }
}

impl<C: Cpu> Machine<C> {
    /// Whether what stands between the devices of `group` and the
    /// others reads as it did at boot (hardware layer design §5e,
    /// H5-14): every word kept for the group is read again, at most
    /// [`crate::pci::MOST_WATCHED`] of them. `false` too for a
    /// machine that was given nothing to read, and for a list that
    /// does not read as one, which also breaks the machine.
    pub fn path_stands(&mut self, group: u16) -> bool {
        let Some((at, count)) = self.watches else {
            return false;
        };
        let mut read = 0u16;
        for n in 0..u64::from(count) {
            let words = n
                .checked_mul(16)
                .and_then(|offset| at.checked_add(offset))
                .and_then(|first| Some((first, first.checked_add(8)?)))
                .map(|(first, second)| [self.cpu.load_word(first), self.cpu.load_word(second)]);
            let Some(watch) = words.and_then(crate::pci::Watch::read) else {
                self.fail(Broken::BadObject);
                return false;
            };
            if watch.group != group {
                continue;
            }
            read = read.saturating_add(1);
            if read > crate::pci::MOST_WATCHED {
                self.fail(Broken::BadObject);
                return false;
            }
            if !watch.holds(self.cpu.load_config(watch.at)) {
                return false;
            }
        }
        true
    }
}

impl<C: Cpu> Hardware for Machine<C> {
    fn interrupt(&mut self, cores: u64) {
        // A core there is none of, or the one that asks: the kernel
        // names neither, so either is a fault of the kernel's.
        let own = cores.checked_shr(self.core).unwrap_or(0) & 1 == 1;
        if own || cores.checked_shr(self.count).unwrap_or(0) != 0 {
            self.fail(Broken::WrongCore);
        }
        for (core, id) in (0..self.count).zip(self.cores) {
            if core != self.core && cores.checked_shr(core).unwrap_or(0) & 1 == 1 {
                let target = u64::from(id).checked_shl(32).unwrap_or(0);
                self.cpu
                    .write_msr(msr::INTERRUPT_COMMAND, target | u64::from(SERVE_VECTOR));
            }
        }
    }

    fn forget<M: Mem>(&mut self, _mem: &M, core: u32, _space: Header, vaddr: u64, bits: u8) {
        if !self.own(core) {
            return;
        }
        // Whatever address space the range is of: with no tags the
        // core holds translations of the loaded one only, and
        // forgetting an address of another is work for nothing and
        // never wrong.
        let pages = bits.saturating_sub(12);
        if pages > MOST_PAGES_BITS {
            self.reload();
            return;
        }
        let count = 1u64.checked_shl(u32::from(pages)).unwrap_or(1);
        let mut at = vaddr;
        for _ in 0..count {
            self.cpu.forget_page(at);
            at = at.wrapping_add(4096);
        }
    }

    fn forget_space<M: Mem>(&mut self, _mem: &M, core: u32, _space: Header) {
        if !self.own(core) {
            return;
        }
        // A table may have left its address space and may be another's
        // top table when next loaded.
        self.learned = None;
        self.reload();
    }

    /// A unit knows a domain by the number of each group attached to
    /// it ([`iommu::domain_number`]): one command for each group, to
    /// every unit.
    fn device_forget<M: Mem>(
        &mut self,
        _mem: &M,
        _domain: Header,
        groups: &GroupSet,
        vaddr: u64,
        bits: u8,
    ) {
        for group in Self::each_group(groups) {
            let command = iommu::domain_number(group)
                .and_then(|number| amdvi::invalidate_pages(number, vaddr, bits));
            match command {
                Some(command) => self.command_all(command),
                None => self.fail(Broken::BadObject),
            }
        }
    }

    fn device_forget_domain<M: Mem>(&mut self, _mem: &M, _domain: Header, groups: &GroupSet) {
        for group in Self::each_group(groups) {
            match iommu::domain_number(group) {
                Some(number) => self.command_all(amdvi::invalidate_domain(number)),
                None => self.fail(Broken::BadObject),
            }
        }
    }

    /// The entry of every function of the group, and of every number
    /// one of them is also known by, is written and its unit told to
    /// read it again; then every unit forgets all it holds under the
    /// group's number, which was of where the group stood before.
    /// The order is the order the units take it in: a device that is
    /// blocked first brings nothing back.
    fn device_set<M: Mem>(&mut self, mem: &M, group: u16, to: Option<(Header, Header)>) {
        let Some(number) = iommu::domain_number(group) else {
            self.fail(Broken::BadObject);
            return;
        };
        let entry = match to {
            None => amdvi::blocked(),
            Some((_, top)) => {
                let root = top.body(mem).ok().map(Phys::raw);
                match root.and_then(|root| amdvi::translating(root, DMA_LEVELS, number)) {
                    Some(entry) => entry,
                    None => {
                        self.fail(Broken::BadObject);
                        return;
                    }
                }
            }
        };
        // Whether the log says what it is refused stays as it is.
        let base = self.noted_at();
        let told = base.is_some_and(|b| Noted::read(&Through(&mut self.cpu), b, group).told);
        let [first, second, third, fourth] = entry;
        let entry = [first, amdvi::second(second, told), third, fourth];
        let whole = self.each_function(group, |m, unit, id| {
            if iommu::set_entry(&mut Through(&mut m.cpu), &unit, id, entry).is_err() {
                m.fail(Broken::CommandsFull);
            }
        });
        if !whole {
            return;
        }
        self.command_all(amdvi::invalidate_domain(number));
    }

    fn device_wait(&mut self, serial: u64) {
        // Whenever something is asked of the units their logs are
        // looked at: a unit that says it could not take what the
        // kernel wrote is not asked for more.
        self.events(iommu::MOST_EVENTS, |_, _| {});
        self.asked = self.asked.max(serial);
        for unit in self.units {
            let Some(unit) = unit else { continue };
            match amdvi::completion_wait(unit.answer, serial) {
                Some(command) => self.command(unit, command),
                None => self.fail(Broken::BadObject),
            }
        }
    }

    fn load_root<M: Mem>(&mut self, mem: &M, core: u32, root: Option<(Header, Header)>) {
        if !self.own(core) {
            return;
        }
        // No space's number is used yet: every load forgets all
        // (decision H-D2).
        let Some((_, root)) = root else {
            self.kernel_only();
            return;
        };
        let table = match (root.has_kernel_half(mem), root.body(mem), root.born(mem)) {
            (Ok(true), Ok(body), Ok(born)) if body.raw() & 0xfff == 0 => Ok((body.raw(), born)),
            (Ok(false), _, _) => Err(Broken::NoKernelHalf),
            _ => Err(Broken::BadObject),
        };
        let (body, born) = match table {
            Ok(table) => table,
            Err(why) => {
                self.fail(why);
                self.kernel_only();
                return;
            }
        };
        if self.learned != Some((body, born)) {
            if self.barrier {
                self.cpu.write_msr(msr::PREDICTOR_COMMAND, msr::BARRIER);
            }
            self.cpu.fill_return_stack();
            self.learned = Some((body, born));
        }
        let table = TopTable(body);
        self.loaded = Some(table);
        self.cpu.write_root(table);
    }

    fn load_registers<M: Mem>(&mut self, mem: &M, core: u32, thread: Header) {
        if !self.own(core) {
            return;
        }
        // Whatever general registers were kept here were another
        // thread's, saved or dropped before this call; this thread's
        // are read from where it keeps them when it leaves.
        self.general = None;
        // The word is read as the processor wrote it, not through the
        // kernel's memory: the save that set it went the same way.
        match Self::area(mem, thread) {
            Some(area) => {
                let saved = self.cpu.load_word(area.wrapping_add(self.saved_word)) != 0;
                // Nothing was ever saved there: the thread starts with
                // the state every thread starts with, and with nothing
                // of whoever ran here before.
                if !saved {
                    self.load_first();
                } else if !self.cpu.restore(area, self.mask) {
                    // The one fault of the kernel's that it goes on
                    // from: the processor would not load the area.
                    // Nothing of it is loaded and what was loaded
                    // before may still be, so the first state goes
                    // in, and the thread is remembered for whoever
                    // stops it.
                    self.load_first();
                    self.refused = Some(thread);
                }
            }
            None => {
                self.fail(Broken::BadObject);
                self.load_first();
            }
        }
    }

    fn unload_registers<M: Mem>(&mut self, mem: &M, core: u32, into: Option<Header>) {
        if !self.own(core) {
            return;
        }
        // The general registers of the thread that entered go with
        // the others, or nowhere.
        let general = self.general.take();
        // With no thread to save into there is nothing to do: the
        // next load replaces every register the mask names.
        let Some(thread) = into else { return };
        match Self::area(mem, thread) {
            Some(area) => self.cpu.save(area, self.mask),
            None => self.fail(Broken::BadObject),
        }
        let Some(general) = general else { return };
        let Ok(area) = registers::area(mem, thread) else {
            self.fail(Broken::BadObject);
            return;
        };
        for (i, word) in (0u64..).zip(registers::words(&general)) {
            match area.word(i) {
                Some(at) => self.cpu.store_word(at.raw(), word),
                None => self.fail(Broken::BadObject),
            }
        }
    }

    // The timer is the core's own: only the core itself sets it. It
    // is written as the core leaves ([`Machine::leaves`]), once for
    // all that was asked on the way. A write takes the place of the count
    // before it, and an interrupt the controller already holds for
    // the old count still arrives: the kernel proper finds nothing
    // due then and goes on.
    fn timer(&mut self, core: u32, at: Option<u64>) {
        if core != self.core {
            self.fail(Broken::WrongCore);
            return;
        }
        if (self.timer, at) != (Timer::Off, None) {
            self.timer = Timer::Asked(at);
        }
    }

    // The same interrupt as for a record: a core that is interrupted
    // sets its timer for what it then keeps as it leaves the kernel.
    fn retime(&mut self, cores: u64) {
        self.tell(cores);
    }

    // The same interrupt as for a record: a core that is
    // interrupted looks at both. A core may ask it of itself: it
    // has set its idle word and is about to halt, and the
    // interrupt ends that halt.
    fn wake(&mut self, cores: u64) {
        self.tell(cores);
    }

    fn deliver<M: Mem>(
        &mut self,
        mem: &M,
        core: u32,
        thread: Header,
        answer: Result<u64, columen_abi::Error>,
    ) {
        if !self.own(core) {
            return;
        }
        // As the answer of a call that did not wait: the status
        // where the trap number was, and what came (a badge, a word
        // of bits) where the capability was named.
        let (status, value) = match answer {
            Ok(value) => (0, value),
            Err(error) => (u64::from(error.raw()), 0),
        };
        // An answer the thread made before this receive went without
        // what it carried, or to nobody: said here, beside how the
        // receive ended (kernel spec §6.1.2, review findings C-IPC-5,
        // C-IPC-8).
        let status = match thread.untold(mem) {
            Ok(Answered::Whole) => status,
            Ok(answered) => status | answered.marks(),
            Err(_) => {
                self.fail(Broken::BadObject);
                return;
            }
        };
        // And the words of a message or of an answer that came with
        // it, with their header: the thread carries them until now
        // (kernel design §6.1). An error comes alone.
        let message = match (answer, thread.message(mem)) {
            (Ok(_), Ok(message)) => message,
            (Err(_), Ok(_)) => None,
            (_, Err(_)) => {
                self.fail(Broken::BadObject);
                return;
            }
        };
        let mut places = [(columen_abi::x86_64::TRAP, status); 3 + columen_core::MESSAGE_WORDS];
        let mut count = 2usize;
        if let Some(place) = places.get_mut(1) {
            *place = (columen_abi::x86_64::CAPABILITY, value);
        }
        if let Some(message) = message {
            let words = columen_abi::x86_64::WORDS.into_iter().zip(message.words);
            let all = core::iter::once((columen_abi::x86_64::INFO, message.info)).chain(words);
            for (place, word) in places.iter_mut().skip(2).zip(all) {
                *place = word;
                count = count.saturating_add(1);
            }
        }
        let places = places.into_iter().take(count);
        // The thread's registers are the machine's if the thread
        // entered here and they have not left since; otherwise they
        // are where the thread keeps them, and are read from there
        // when the core leaves for it.
        if let Some(r) = self.general.as_mut() {
            for (register, word) in places {
                if let Some(place) = r.general.get_mut(usize::from(register.raw())) {
                    *place = word;
                }
            }
            return;
        }
        let Ok(area) = registers::area(mem, thread) else {
            self.fail(Broken::BadObject);
            return;
        };
        for (register, word) in places {
            match area.word(u64::from(register.raw())) {
                Some(at) => self.cpu.store_word(at.raw(), word),
                None => self.fail(Broken::BadObject),
            }
        }
    }

    fn registers_ok(words: &[u64]) -> bool {
        registers::from_words(words).is_some_and(|given| registers::clean(&given).is_ok())
    }

    /// The entries are written into the group's table at once: on,
    /// each sends what names it to the handler's core at the
    /// handler's vector; off, each refuses. A core whose number at
    /// the interrupt controller a narrow entry cannot hold is never
    /// named here: the boot gives the kernel no vectors then.
    fn irq_set(&mut self, irq: &columen_core::Irq, on: bool) {
        #[cfg(feature = "measure")]
        let from = self.cpu.time();
        self.entries_set(irq, on);
        #[cfg(feature = "measure")]
        self.measured(0, from);
    }

    /// Every unit is told to read again the table of every number
    /// the group's functions speak under. A function is kept once
    /// for each unit of its segment, and every unit is told each
    /// time: no command goes to one unit alone (review of 81ffda4).
    fn irq_forget(&mut self, irq: &columen_core::Irq) {
        #[cfg(feature = "measure")]
        let from = self.cpu.time();
        self.entries_forgotten(irq);
        #[cfg(feature = "measure")]
        self.measured(1, from);
    }
}

impl<C: Cpu> Machine<C> {
    /// What was spent on interrupt table entries since this was last
    /// asked: writing them, and telling the IOMMUs to forget them.
    #[cfg(feature = "measure")]
    pub fn told(&mut self) -> [u64; 2] {
        core::mem::take(&mut self.told)
    }

    /// What this core did with its timer last.
    #[cfg(feature = "measure")]
    pub const fn doings(&self) -> Doings {
        self.doings
    }

    /// What the timer is set for by the processor's own register: 0
    /// once it has fired. `None` for a timer that counts down.
    #[cfg(feature = "measure")]
    pub fn timer_register(&self) -> Option<u64> {
        let register = crate::x86_64::apic::msr::DEADLINE;
        self.once.is_none().then(|| self.cpu.read_msr(register))
    }

    /// One more went this way.
    #[cfg(feature = "measure")]
    pub fn went(&mut self, way: usize) {
        if let Some(n) = self.ways.get_mut(way) {
            *n = n.saturating_add(1);
        }
    }

    /// How many went each way since this was last asked.
    #[cfg(feature = "measure")]
    pub fn ways(&mut self) -> [u64; WAYS] {
        core::mem::take(&mut self.ways)
    }

    #[cfg(feature = "measure")]
    fn measured(&mut self, which: usize, from: u64) {
        let spent = self.cpu.time().saturating_sub(from);
        if let Some(sum) = self.told.get_mut(which) {
            *sum = sum.saturating_add(spent);
        }
    }

    /// The functions of a group, and every number one of them is also
    /// known by: `f` for each, with the unit that is told of it.
    /// `false`, and the machine broken, for a list that is not as the
    /// boot made it.
    fn each_function(&mut self, group: u16, mut f: impl FnMut(&mut Self, Unit, u16)) -> bool {
        let (at, count) = self.functions.unwrap_or((0, 0));
        for n in 0..u64::from(count) {
            let word = n
                .checked_mul(8)
                .and_then(|offset| at.checked_add(offset))
                .map(|at| self.cpu.load_word(at));
            let Some(function) = word.and_then(iommu::Function::read) else {
                self.fail(Broken::BadObject);
                return false;
            };
            if function.group != group {
                continue;
            }
            let place = usize::from(function.unit);
            let Some(unit) = self.units.get(place).copied().flatten() else {
                self.fail(Broken::BadObject);
                return false;
            };
            f(self, unit, function.id);
        }
        true
    }

    /// Where what the logs say of the groups is noted: after their
    /// interrupt tables.
    fn noted_at(&self) -> Option<u64> {
        self.interrupts?.get().checked_add(iommu::NOTED)
    }

    /// Whether the log says what the units refuse the group (kernel
    /// spec §7.5): it does while a handler hears it, and at no other
    /// time. Before it begins, the logs are read to their end: none of
    /// it is of the time that begins now. What was noted before stays
    /// for the holder's question. Nothing waits for the units: until they have
    /// read the entries again they say too little or too much, and
    /// what is said after a handler went is nobody's.
    fn listen(&mut self, group: u16, on: bool) {
        let Some(base) = self.noted_at() else {
            self.fail(Broken::BadObject);
            return;
        };
        if on {
            // First, for what is logged before it is read below.
            self.may_speak(group);
            self.events(iommu::WHOLE_LOG, |_, _| {});
        }
        let noted = Noted {
            told: on,
            news: false,
            ..Noted::read(&Through(&mut self.cpu), base, group)
        };
        noted.keep(&mut Through(&mut self.cpu), base, group);
        self.each_function(group, |m, unit, id| {
            if iommu::tell(&mut Through(&mut m.cpu), &unit, id, on).is_err() {
                m.fail(Broken::CommandsFull);
            }
        });
    }

    /// The Device of a group is issued: what the logs hold and what
    /// was noted of the group is the last holder's, and is forgotten.
    pub fn device_begins(&mut self, group: u16) {
        self.events(iommu::WHOLE_LOG, |_, _| {});
        if let Some(base) = self.noted_at() {
            Noted::default().keep(&mut Through(&mut self.cpu), base, group);
        }
    }

    /// The units of a group may interrupt again, where they had done it
    /// too often and time has passed ([`iommu::speak`]). The logs are read
    /// after this and not before: it takes away the mark of what they
    /// hold.
    fn may_speak(&mut self, group: u16) {
        let now = self.time();
        self.each_function(group, |m, unit, _| {
            if iommu::speak(&mut Through(&mut m.cpu), &unit, now).is_err() {
                m.fail(Broken::EventLog);
            }
        });
    }

    /// The units' own interrupt came: their marks for it are taken
    /// away first, so that whatever is logged from here on sends
    /// another; then the logs are read to the end they have now. The
    /// groups that were refused something since the last time this was
    /// asked, and that somebody heard then. What the interrupt cost is
    /// bounded by time ([`iommu::spent`]).
    pub fn units_spoke(&mut self) -> GroupSet {
        let mut marked = [false; MAX_UNITS];
        for (unit, marked) in self.units.iter().zip(&mut marked) {
            let Some(unit) = unit else { continue };
            match iommu::spoken(&mut Through(&mut self.cpu), unit) {
                Ok(was) => *marked = was,
                Err(_) => self.broken = self.broken.or(Some(Broken::EventLog)),
            }
        }
        self.events(iommu::WHOLE_LOG, |_, _| {});
        let now = self.time();
        let tables = self.interrupts.map(core::num::NonZeroU64::get);
        for (unit, marked) in self.units.iter().zip(marked) {
            let Some(unit) = unit.as_ref().filter(|_| marked) else {
                continue;
            };
            if iommu::spent(&mut Through(&mut self.cpu), unit, tables, now).is_err() {
                self.broken = self.broken.or(Some(Broken::EventLog));
            }
        }
        self.with_news()
    }

    /// The groups something was noted of since this was last asked.
    fn with_news(&mut self) -> GroupSet {
        let mut set = GroupSet::default();
        let Some(base) = self.noted_at() else {
            return set;
        };
        for group in 0..columen_core::MOST_GROUPS {
            let io = &mut Through(&mut self.cpu);
            let noted = Noted::read(io, base, group);
            if !noted.news {
                continue;
            }
            Noted {
                news: false,
                ..noted
            }
            .keep(io, base, group);
            if let Some(word) = set.get_mut(usize::from(group / 64)) {
                *word |= 1u64.checked_shl(u32::from(group % 64)).unwrap_or(0);
            }
        }
        set
    }

    /// The question of a group's holder (kernel spec §7.5): what was
    /// noted since it was last asked ([`Noted::answer`]). The logs are
    /// read to their end first, since one that is full says nothing
    /// more until it has been; and what is answered is no news.
    pub fn refusals(&mut self, group: u16) -> u64 {
        self.may_speak(group);
        self.events(iommu::WHOLE_LOG, |_, _| {});
        let Some(base) = self.noted_at() else {
            return 0;
        };
        let io = &mut Through(&mut self.cpu);
        let noted = Noted::read(io, base, group);
        Noted {
            told: noted.told,
            answered: noted.address,
            ..Noted::default()
        }
        .keep(io, base, group);
        let mut silent = false;
        self.each_function(group, |m, unit, _| {
            silent |= unit.silent || iommu::hushed(&Through(&mut m.cpu), &unit);
        });
        noted.answer(silent)
    }

    /// The address that goes with the last answer.
    pub fn refused_address(&mut self, group: u16) -> u64 {
        let base = self.noted_at();
        base.map_or(0, |b| {
            Noted::read(&Through(&mut self.cpu), b, group).answered
        })
    }

    fn entries_set(&mut self, irq: &columen_core::Irq, on: bool) {
        if irq.of_refusals() {
            self.listen(irq.group, on);
            return;
        }
        let entry = if on {
            let vector = FIRST_HANDLER_VECTOR.checked_add(irq.vector);
            let to = self.cores.get(usize::from(irq.core)).copied();
            let entry = to
                .filter(|_| u32::from(irq.core) < self.count && irq.vector < HANDLER_VECTORS)
                .zip(vector)
                .and_then(|(to, vector)| amdvi::interrupt_entry(to, vector));
            match entry {
                Some(entry) => entry,
                None => {
                    self.fail(Broken::BadObject);
                    return;
                }
            }
        } else {
            amdvi::INTERRUPT_REFUSED
        };
        let table = self
            .interrupts
            .and_then(|base| iommu::interrupt_table(base.get(), irq.group));
        let Some(table) = table else {
            self.fail(Broken::BadObject);
            return;
        };
        for n in 0..irq.count {
            let index = irq.index.checked_add(n);
            let written = index.is_some_and(|i| {
                iommu::set_interrupt(&mut Through(&mut self.cpu), table, i, entry)
            });
            if !written {
                self.fail(Broken::BadObject);
                return;
            }
        }
    }

    fn entries_forgotten(&mut self, irq: &columen_core::Irq) {
        // One for refused accesses is no entry a unit remembers.
        if irq.of_refusals() {
            return;
        }
        self.each_function(irq.group, |m, _, id| {
            m.command_all(amdvi::invalidate_interrupts(id));
        });
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use columen_core::{ArrayMem, Boot, Kernel, Keys, Phys};
    use std::collections::BTreeMap;
    use std::vec;
    use std::vec::Vec;

    /// Where the recorder keeps what a model-specific register
    /// reads as, among its words.
    const MSRS: u64 = 0xffff_0000_0000_0000;
    /// Where, beside them, the recorder keeps what `time` reads.
    const TIME: u64 = 0x1_0000_0000;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Did {
        Root(u64),
        Page(u64),
        Msr(u32, u64),
        Save(u64, u64),
        Restore(u64, u64),
        Fill,
        Store(u64, u64),
        In(u16, Width),
        Out(u16, Width, u32),
    }

    /// A processor that writes down what it is told, with memory that
    /// holds what was stored and reads zero elsewhere.
    #[derive(Default)]
    struct Recorder {
        /// A register whose waiting interrupts go when the timer's
        /// deadline is written nought.
        takes_back: Option<u64>,
        did: Vec<Did>,
        words: BTreeMap<u64, u64>,
        /// Registers that read as this whatever was written.
        stuck: BTreeMap<u64, u64>,
        /// Areas the processor will not load.
        refuses: Vec<u64>,
        /// One register, and what the processor knows of it: it does
        /// not write what it takes the area to have already.
        skips: Option<Skips>,
    }

    /// What a processor that skips goes by: what the register holds,
    /// the area it was last loaded from, and whether the program
    /// wrote it since.
    #[derive(Clone, Copy, Default)]
    struct Skips {
        held: u64,
        loaded: u64,
        written: bool,
        skipped: u32,
    }

    /// Where in a saved form that register is.
    const HELD_AT: u64 = 160;

    impl Cpu for Recorder {
        fn write_root(&mut self, table: TopTable) {
            self.did.push(Did::Root(table.address()));
        }
        fn read_root(&self) -> u64 {
            0
        }
        fn forget_page(&mut self, vaddr: u64) {
            self.did.push(Did::Page(vaddr));
        }
        fn write_msr(&mut self, msr: u32, value: u64) {
            if let (0x6e0, 0, Some(register)) = (msr, value, self.takes_back) {
                self.words.insert(register, 0);
            }
            self.did.push(Did::Msr(msr, value));
        }
        fn read_msr(&self, msr: u32) -> u64 {
            self.load_word(MSRS + u64::from(msr))
        }
        fn time(&self) -> u64 {
            self.load_word(MSRS + TIME)
        }
        fn save(&mut self, area: u64, mask: u64) {
            self.did.push(Did::Save(area, mask));
            if let Some(skips) = self.skips.as_mut() {
                if skips.loaded == area && !skips.written {
                    skips.skipped += 1;
                } else {
                    self.words.insert(area + HELD_AT, skips.held);
                }
                // The header it always writes.
                self.words.insert(area + SAVED_WORD, 1 << 63 | mask);
            }
        }
        fn restore(&mut self, area: u64, mask: u64) -> bool {
            self.did.push(Did::Restore(area, mask));
            let held = self.load_word(area + HELD_AT);
            if let Some(skips) = self.skips.as_mut() {
                *skips = Skips {
                    held,
                    loaded: area,
                    written: false,
                    skipped: skips.skipped,
                };
            }
            !self.refuses.contains(&area)
        }
        fn fill_return_stack(&mut self) {
            self.did.push(Did::Fill);
        }
        fn load_word(&self, at: u64) -> u64 {
            self.stuck
                .get(&at)
                .or_else(|| self.words.get(&at))
                .copied()
                .unwrap_or(0)
        }
        fn store_word(&mut self, at: u64, word: u64) {
            self.did.push(Did::Store(at, word));
            self.words.insert(at, word);
        }
        fn load_register(&self, unit: u64, offset: u64) -> u64 {
            self.load_word(unit + offset)
        }
        fn load_config(&self, at: u64) -> u32 {
            self.load_word(at) as u32
        }
        fn store_register(&mut self, unit: u64, offset: u64, word: u64) {
            self.store_word(unit + offset, word);
        }
        fn port_in(&mut self, port: u16, width: Width) -> u32 {
            self.did.push(Did::In(port, width));
            0x5a00 | u32::from(width.raw())
        }
        fn port_out(&mut self, port: u16, width: Width, value: u32) {
            self.did.push(Did::Out(port, width, value));
        }
    }

    const KERNEL_ROOT: u64 = 0x7000_0000;
    const MASK: u64 = 0xe7;
    const FRESH: u64 = 0x7000_2000;
    const SAVED_WORD: u64 = crate::x86_64::extended::FORMAT_WORD;
    const IDS: [u32; 3] = [0, 0x21, 0x1_0002];
    const UNIT: Unit = Unit {
        registers: 0xfeb8_0000,
        table: 0x7100_0000,
        commands: 0x7140_0000,
        answer: 0x7140_1008,
        events: 0x7140_2000,
        seen: 0x7140_1100,
        silent: false,
        every: 1000,
    };
    const BASE: u64 = 0x10_0000;

    fn machine(core: u32, units: &[Unit]) -> Machine<Recorder> {
        Machine::new(
            Recorder::default(),
            &Setup {
                core,
                cores: &IDS,
                kernel_root: KERNEL_ROOT,
                mask: MASK,
                fresh: FRESH,
                saved_word: SAVED_WORD,
                barrier: true,
                units,
                functions: None,
                watches: None,
                interrupts: None,
                once: None,
                least: 0,
                ports: Kept::ALWAYS,
            },
        )
        .unwrap()
    }

    fn took(m: &mut Machine<Recorder>) -> Vec<Did> {
        std::mem::take(&mut m.cpu_mut().did)
    }

    /// A kernel with nothing in it but what boot makes, for a memory
    /// to pass and an object that is no table and no thread.
    fn kernel() -> (Kernel<ArrayMem<8192>>, Header) {
        let at = |offset: u64| Phys::new(BASE + offset).unwrap();
        let boot = Boot {
            root_header: at(0x8800),
            root_body: at(0x8000),
            root_slot_bits: 4,
            untyped_header: at(0x8840),
            untyped_base: at(0),
            untyped_bits: 15,
            controls: None,
            sched_control: None,
            devices: &[],
            cores: None,
            kernel_half: None,
            irq_control: None,
            io_ports: None,
            published: None,
            groups: None,
            owned: &[],
            more: &[],
        };
        Kernel::boot(ArrayMem::<8192>::new(at(0), 0), Keys::new(1, 2), boot).unwrap()
    }

    /// The processor leaves out of a save what it takes the area to
    /// have already: what it loaded from there and the program did
    /// not change. That is right only while nobody else writes the
    /// area. Where a thread was deleted and another is made of the
    /// same memory, on the same core, the new one begins with the
    /// first state and keeps what it has, whoever was there before
    /// (the note on vector registers, §3).
    #[test]
    fn a_page_used_again_is_never_taken_for_the_one_that_was_loaded() {
        const FIRST: u64 = 0x11;
        let (k, thread) = kernel();
        let area = thread.body(k.mem()).unwrap().raw() + THREAD_EXTENDED;
        let mut m = machine(0, &[]);
        m.cpu_mut().words.insert(FRESH + HELD_AT, FIRST);
        m.cpu_mut().skips = Some(Skips::default());
        let held = |m: &mut Machine<Recorder>| m.cpu_mut().skips.unwrap().held;
        let writes = |m: &mut Machine<Recorder>, value: u64| {
            let skips = m.cpu_mut().skips.as_mut().unwrap();
            (skips.held, skips.written) = (value, true);
        };
        // The first one writes, goes, comes back, writes nothing and
        // goes: the processor skips, and it is right.
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(held(&mut m), FIRST);
        writes(&mut m, 7);
        m.unload_registers(k.mem(), 0, Some(thread));
        m.load_registers(k.mem(), 0, thread);
        m.unload_registers(k.mem(), 0, Some(thread));
        assert_eq!(m.cpu_mut().skips.unwrap().skipped, 1);
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(held(&mut m), 7);
        // It is deleted while it has the core, its memory is cleared,
        // and the next thread is made there. It writes nothing before
        // it goes: what it began with is what it finds.
        m.unload_registers(k.mem(), 0, None);
        m.cpu_mut()
            .words
            .retain(|at, _| !(area..area + 3072).contains(at));
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(held(&mut m), FIRST);
        m.unload_registers(k.mem(), 0, Some(thread));
        writes(&mut m, 9);
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(held(&mut m), FIRST);
        assert_eq!(m.cpu_mut().skips.unwrap().skipped, 1);
    }

    /// The processor saves and loads extended registers only at an
    /// address that is a multiple of 64, and faults on any other; the
    /// translator in the cloud does not (review list C-H4-18, 6).
    /// The area is where the thread's body puts it, a thread's body
    /// begins on a page, and an area that is not so placed is never
    /// handed to the processor.
    #[test]
    fn the_area_of_extended_registers_is_placed_as_the_processor_needs() {
        const _: () = assert!(THREAD_EXTENDED.is_multiple_of(64));
        let (k, thread) = kernel();
        let body = thread.body(k.mem()).unwrap().raw();
        assert_eq!(body % 4096, 0);
        let area = Machine::<Recorder>::area(k.mem(), thread).unwrap();
        assert_eq!(area, body + THREAD_EXTENDED);
        assert_eq!(area % 64, 0);
        let mut m = machine(0, &[]);
        m.unload_registers(k.mem(), 0, Some(thread));
        m.load_registers(k.mem(), 0, thread);
        for did in took(&mut m) {
            let (Did::Save(at, _) | Did::Restore(at, _)) = did else {
                continue;
            };
            assert_eq!(at % 64, 0, "{did:?}");
        }
    }

    /// A thread's registers are loaded from its area if anything was
    /// ever saved there, and from the kernel's first state if not.
    /// An area the processor refuses is the one fault the kernel
    /// goes on from: the first state is loaded in its place and the
    /// thread is named, once, for whoever stops it.
    #[test]
    fn registers_are_loaded_from_the_thread_or_the_first_state_and_a_refusal_is_recovered() {
        let (k, thread) = kernel();
        let area = thread.body(k.mem()).unwrap().raw() + THREAD_EXTENDED;
        let mut m = machine(0, &[]);
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(took(&mut m), [Did::Restore(FRESH, MASK)]);
        m.unload_registers(k.mem(), 0, Some(thread));
        assert_eq!(took(&mut m), [Did::Save(area, MASK)]);
        m.unload_registers(k.mem(), 0, None);
        assert_eq!(took(&mut m), []);
        // Saved: the word the processor writes is there.
        m.cpu_mut().words.insert(area + SAVED_WORD, 1 << 63 | MASK);
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(took(&mut m), [Did::Restore(area, MASK)]);
        assert_eq!((m.refused(), m.broken()), (None, None));

        // Refused by the processor.
        m.cpu_mut().refuses.push(area);
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(
            took(&mut m),
            [Did::Restore(area, MASK), Did::Restore(FRESH, MASK)]
        );
        assert_eq!(m.broken(), None);
        assert_eq!(m.refused(), Some(thread));
        assert_eq!(m.refused(), None);

        // The first state itself refused: nobody can run.
        let mut m = machine(0, &[]);
        m.cpu_mut().refuses.push(FRESH);
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(took(&mut m), [Did::Restore(FRESH, MASK)]);
        assert_eq!(m.broken(), Some(Broken::NoFirstState));
        let mut m = machine(0, &[]);
        m.cpu_mut().words.insert(area + SAVED_WORD, 1);
        m.cpu_mut().refuses.extend([area, FRESH]);
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(
            took(&mut m),
            [Did::Restore(area, MASK), Did::Restore(FRESH, MASK)]
        );
        assert_eq!(m.broken(), Some(Broken::NoFirstState));

        // Where the processor has only the standard form, the word
        // that says "saved" is another, and the compacted form's
        // says nothing.
        let mut m = Machine::new(
            Recorder::default(),
            &Setup {
                core: 0,
                cores: &IDS,
                kernel_root: KERNEL_ROOT,
                mask: 0x7,
                fresh: FRESH,
                saved_word: crate::x86_64::extended::SSE_CONTROL_WORD,
                barrier: true,
                units: &[],
                functions: None,
                watches: None,
                interrupts: None,
                once: None,
                least: 0,
                ports: Kept::ALWAYS,
            },
        )
        .unwrap();
        m.cpu_mut()
            .words
            .insert(area + crate::x86_64::extended::FORMAT_WORD, 1);
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(took(&mut m), [Did::Restore(FRESH, 0x7)]);
        m.cpu_mut().words.insert(
            area + crate::x86_64::extended::SSE_CONTROL_WORD,
            0xffbf_0000_1f80,
        );
        m.load_registers(k.mem(), 0, thread);
        assert_eq!(took(&mut m), [Did::Restore(area, 0x7)]);
    }

    /// When a device of a group is attached, every word kept for the
    /// group at boot is read again and no word of another group; one
    /// that reads otherwise in a bit that counts says the path does
    /// not stand. A machine given no list says so of every group: it
    /// cannot know. A list that does not read as one breaks the
    /// machine.
    #[test]
    fn a_groups_path_stands_while_every_word_kept_for_it_reads_as_it_did() {
        use crate::pci::Watch;
        const KEPT: u64 = 0x7200_0000;
        const CONFIG: u64 = 0xe000_0000;
        let watches = [
            (1u16, CONFIG, u32::MAX, 0x11e8_1234u32),
            (1, CONFIG + 0x0c, 0x00ff_0000, 0),
            (2, CONFIG + 0x1000, u32::MAX, 0x0001_1022),
            (2, CONFIG + 0x1104, 0xffff_0000, 0x001f_0000),
            (2, CONFIG + 0x2000, 0xffff, 0xffff),
        ];
        let made = |count: u32| {
            let mut m = Machine::new(
                Recorder::default(),
                &Setup {
                    core: 0,
                    cores: &IDS,
                    kernel_root: KERNEL_ROOT,
                    mask: MASK,
                    fresh: FRESH,
                    saved_word: SAVED_WORD,
                    barrier: true,
                    units: &[UNIT],
                    functions: None,
                    watches: Some((KEPT, count)),
                    interrupts: None,
                    once: None,
                    least: 0,
                    ports: Kept::ALWAYS,
                },
            )
            .unwrap();
            for (n, (group, at, mask, value)) in (0u64..).zip(watches) {
                let [first, second] = Watch {
                    group,
                    at,
                    mask,
                    value,
                }
                .words()
                .unwrap();
                m.cpu_mut().words.insert(KEPT + 16 * n, first);
                m.cpu_mut().words.insert(KEPT + 16 * n + 8, second);
            }
            // Configuration space as it was at boot, with bits set
            // that do not count.
            let config = &mut m.cpu_mut().words;
            config.insert(CONFIG, 0x11e8_1234);
            config.insert(CONFIG + 0x0c, 0xff00_ffff);
            config.insert(CONFIG + 0x1000, 0x0001_1022);
            config.insert(CONFIG + 0x1104, 0x001f_001f);
            config.insert(CONFIG + 0x2000, 0xffff_ffff);
            m
        };
        let mut m = made(5);
        assert!(m.path_stands(1) && m.path_stands(2));
        // A group nothing is kept for has nothing that changed.
        assert!(m.path_stands(0));
        assert!(took(&mut m).is_empty(), "nothing is written");
        // Each word of group 2, changed in a bit that counts.
        for (at, now) in [
            (CONFIG + 0x1000, 0x0002_1022u64),
            (CONFIG + 0x1104, 0x001d_001f),
            (CONFIG + 0x2000, 0x1234_8086),
        ] {
            let mut m = made(5);
            m.cpu_mut().words.insert(at, now);
            assert!(!m.path_stands(2), "{at:#x}");
            assert!(m.path_stands(1), "{at:#x}");
            assert_eq!(m.broken(), None);
        }
        let mut m = made(5);
        m.cpu_mut().words.insert(CONFIG + 0x0c, 0x0080_0000);
        assert!(!m.path_stands(1) && m.path_stands(2));
        // Only as many words as the boot said are a list.
        let mut m = made(3);
        m.cpu_mut().words.insert(CONFIG + 0x1104, 0);
        assert!(m.path_stands(2));
        // No list: no group's path is known to stand.
        let mut none = machine(0, &[UNIT]);
        assert!(!none.path_stands(0) && !none.path_stands(1));
        assert_eq!(none.broken(), None);
        // A word that is no watch.
        let mut m = made(5);
        m.cpu_mut().words.insert(KEPT + 16, 0);
        assert!(!m.path_stands(2));
        assert_eq!(m.broken(), Some(Broken::BadObject));
        // More words for one group than a group can have.
        let mut m = made(200);
        let [first, second] = Watch {
            group: 7,
            at: CONFIG,
            mask: u32::MAX,
            value: 0x11e8_1234,
        }
        .words()
        .unwrap();
        for n in 5..200u64 {
            m.cpu_mut().words.insert(KEPT + 16 * n, first);
            m.cpu_mut().words.insert(KEPT + 16 * n + 8, second);
        }
        assert!(m.path_stands(1));
        assert!(!m.path_stands(7));
        assert_eq!(m.broken(), Some(Broken::BadObject));
    }

    #[test]
    fn a_machine_is_made_only_for_a_core_there_is() {
        let setup = |core, cores: &'static [u32], kernel_root| Setup {
            core,
            cores,
            kernel_root,
            mask: MASK,
            fresh: FRESH,
            saved_word: SAVED_WORD,
            barrier: true,
            units: &[],
            functions: None,
            watches: None,
            interrupts: None,
            once: None,
            least: 0,
            ports: Kept::ALWAYS,
        };
        let made = |s: Setup<'_>| Machine::new(Recorder::default(), &s).is_some();
        assert!(made(setup(2, &IDS, KERNEL_ROOT)));
        assert!(!made(setup(3, &IDS, KERNEL_ROOT)));
        assert!(!made(setup(0, &[], KERNEL_ROOT)));
        assert!(!made(setup(0, &IDS, KERNEL_ROOT + 8)));
        static MANY: [u32; 64] = [0; 64];
        assert!(made(setup(62, &MANY[..63], KERNEL_ROOT)));
        assert!(!made(setup(62, &MANY, KERNEL_ROOT)));
        let units = [UNIT; 9];
        let with = |n: usize| Setup {
            units: &units[..n],
            functions: None,
            watches: None,
            interrupts: None,
            once: None,
            least: 0,
            ports: Kept::ALWAYS,
            ..setup(0, &IDS, KERNEL_ROOT)
        };
        assert!(Machine::new(Recorder::default(), &with(8)).is_some());
        assert!(Machine::new(Recorder::default(), &with(9)).is_none());
        // Making one tells the processor nothing.
        assert!(machine(0, &[UNIT]).cpu().did.is_empty());
    }

    #[test]
    fn other_cores_are_interrupted_by_their_own_numbers_and_never_this_one() {
        let icr = |id: u64| Did::Msr(0x830, id << 32 | 0xf0);
        let mut m = machine(1, &[]);
        m.interrupt(0b101);
        assert_eq!(took(&mut m), [icr(0), icr(0x1_0002)]);
        m.interrupt(0);
        assert_eq!(took(&mut m), []);
        assert_eq!(m.broken(), None);
        // Its own bit is no interrupt, and a fault of whoever asked.
        let mut own = machine(1, &[]);
        own.interrupt(0b111);
        assert_eq!(took(&mut own), [icr(0), icr(0x1_0002)]);
        assert_eq!(own.broken(), Some(Broken::WrongCore));
        // A core there is none of.
        m.interrupt(0b1001);
        assert_eq!(m.broken(), Some(Broken::WrongCore));
        assert_eq!(took(&mut m), [icr(0)]);
    }

    /// A core sets its own timer and no other's: the count goes to
    /// the processor's deadline register, nought for none; another
    /// core is told by the interrupt a record sends; and whether the
    /// timer fired is the controller's bit for its vector.
    #[test]
    fn a_core_sets_its_own_timer_and_tells_another_to_set_its() {
        let mut m = machine(1, &[]);
        m.timer(1, Some(0x1234_5678_9abc));
        assert_eq!(took(&mut m), []);
        m.leaves();
        // Once, however often the core leaves.
        m.leaves();
        m.timer(1, None);
        m.leaves();
        assert_eq!(
            took(&mut m),
            [Did::Msr(0x6e0, 0x1234_5678_9abc), Did::Msr(0x6e0, 0)]
        );
        m.retime(0b101);
        assert_eq!(
            took(&mut m),
            [
                Did::Msr(0x830, 0xf0),
                Did::Msr(0x830, 0x1_0002 << 32 | 0xf0)
            ]
        );
        assert_eq!(m.broken(), None);
        m.timer(0, Some(7));
        assert_eq!(took(&mut m), []);
        assert_eq!(m.broken(), Some(Broken::WrongCore));
        let mut m = machine(1, &[]);
        assert!(!m.timer_fired());
        let register = MSRS + 0x810 + u64::from(TIMER_VECTOR / 32);
        m.cpu_mut().words.insert(register, 1 << (TIMER_VECTOR % 32));
        assert!(m.timer_fired());
        m.cpu_mut().words.insert(MSRS + TIME, 99);
        assert_eq!(m.time(), 99);
    }

    /// A write of the time counter shows in the register for its
    /// adjustment: a core that watches it says so, from then on, and
    /// one that does not watch says nothing.
    #[test]
    fn a_time_counter_that_was_written_is_seen_where_its_adjustment_is_watched() {
        let at = MSRS + u64::from(COUNTER_ADJUST);
        let mut m = machine(1, &[]);
        m.cpu_mut().words.insert(at, 5);
        assert!(!m.counter_watched() && m.counter_stands());
        m.watch_counter();
        assert!(m.counter_watched() && m.counter_stands());
        assert_eq!(m.broken(), None);
        m.cpu_mut().words.insert(at, 6);
        assert!(!m.counter_stands());
        assert_eq!(m.broken(), Some(Broken::CounterMoved));
        // Written back, it has still moved once.
        m.cpu_mut().words.insert(at, 5);
        assert!(!m.counter_stands());
        let mut m = machine(1, &[]);
        m.cpu_mut().words.insert(at, 6);
        assert!(m.counter_stands());
        assert_eq!(m.broken(), None);
    }

    /// On a processor whose timer counts down the count that is
    /// meant becomes as many of the timer's counts as lie between
    /// now and then, rounded so that it is late and not early; one
    /// that has come is the least there is, not nought, which is
    /// what none is; and one too far ahead is all the register
    /// holds. The other kind's register is never written.
    #[test]
    fn a_timer_that_counts_down_is_set_from_what_lies_ahead() {
        // A quarter of the counter's rate.
        let rate = crate::x86_64::apic::once_rate(1000, 4000).unwrap();
        assert_eq!(rate.get(), 1 << 30);
        let mut m = Machine::new(
            Recorder::default(),
            &Setup {
                core: 1,
                cores: &IDS,
                kernel_root: KERNEL_ROOT,
                mask: MASK,
                fresh: FRESH,
                saved_word: SAVED_WORD,
                barrier: true,
                units: &[],
                functions: None,
                watches: None,
                interrupts: None,
                once: Some(rate),
                least: 0,
                ports: Kept::ALWAYS,
            },
        )
        .unwrap();
        m.cpu_mut().words.insert(MSRS + TIME, 10_000);
        for at in [14_000, 14_001, 10_000, 9_000] {
            m.timer(1, Some(at));
            m.leaves();
        }
        m.timer(1, None);
        m.leaves();
        m.timer(1, None);
        m.timer(1, Some(u64::MAX));
        m.leaves();
        assert_eq!(
            took(&mut m),
            [
                Did::Msr(0x838, 1001),
                Did::Msr(0x838, 1002),
                Did::Msr(0x838, 1),
                Did::Msr(0x838, 1),
                Did::Msr(0x838, 0),
                Did::Msr(0x838, 0xffff_ffff),
            ]
        );
        assert_eq!(m.broken(), None);
        // A rate is never nought, and a measurement that says
        // nothing gives none.
        assert_eq!(crate::x86_64::apic::once_rate(0, 4000), None);
        assert_eq!(crate::x86_64::apic::once_rate(1000, 0), None);
        assert_eq!(
            crate::x86_64::apic::once_rate(1, u64::MAX).map(core::num::NonZeroU64::get),
            Some(1)
        );
        // Rounded up.
        assert_eq!(
            crate::x86_64::apic::once_rate(1, 3).map(core::num::NonZeroU64::get),
            Some((1 << 32) / 3 + 1)
        );
        // Late, never early: the count times the rate's inverse
        // reaches what was asked, for rates that do not divide.
        let rate = crate::x86_64::apic::once_rate(62_500_000, 4_399_999_000).unwrap();
        for ahead in [1u64, 999, 70_399, 4_399_999, 88_000_000_000] {
            let count = u128::from(crate::x86_64::apic::once_count(rate, ahead));
            assert!((count << 32) / u128::from(rate.get()) >= u128::from(ahead));
        }
    }

    /// A counter that began again: the core adds what the kernel
    /// had counted, its time goes on from there and never back, and
    /// its timer is set by the processor's own count (review
    /// finding C-T-8).
    #[test]
    fn a_core_adds_what_its_counter_lost_and_sets_its_timer_by_the_counter() {
        let mut m = machine(1, &[]);
        m.cpu_mut().words.insert(MSRS + TIME, 10_000);
        assert_eq!((m.time(), m.offset()), (10_000, 0));
        // The counter is at 50 again; the kernel had counted 10,000.
        m.cpu_mut().words.insert(MSRS + TIME, 50);
        m.set_offset(9_950);
        assert_eq!((m.time(), m.offset()), (10_000, 9_950));
        // Never lower.
        m.set_offset(7);
        assert_eq!(m.offset(), 9_950);
        let _ = took(&mut m);
        m.timer(1, Some(14_000));
        m.leaves();
        m.timer(1, None);
        m.leaves();
        assert_eq!(took(&mut m), [Did::Msr(0x6e0, 4_050), Did::Msr(0x6e0, 0)]);
        // A count from before the counter's beginning has passed: it
        // is set for now.
        m.timer(1, Some(9_000));
        m.leaves();
        assert_eq!(took(&mut m), [Did::Msr(0x6e0, 50)]);
        assert_eq!(m.broken(), None);
    }

    /// Where an interrupt of the timer waits already and the next count
    /// is as good as here, the one interrupt does for both: a second
    /// would come after the kernel has asked for a later count, and
    /// look early.
    #[test]
    fn a_timer_is_not_set_again_for_a_moment_ahead_where_its_interrupt_waits() {
        let register = MSRS + 0x820 + u64::from(TIMER_VECTOR / 32);
        for (waits, asked, writes) in [
            (false, 990, &[Did::Msr(0x6e0, 1_030)][..]),
            (true, 990, &[Did::Msr(0x6e0, 1_030), Did::Msr(0x6e0, 0)][..]),
            (
                true,
                1_029,
                &[Did::Msr(0x6e0, 1_030), Did::Msr(0x6e0, 0)][..],
            ),
            (true, 1_030, &[Did::Msr(0x6e0, 1_030)][..]),
            (true, 5_000, &[Did::Msr(0x6e0, 5_000)][..]),
        ] {
            let mut m = machine(1, &[]);
            m.least = 30;
            m.cpu_mut().words.insert(MSRS + TIME, 1_000);
            let bit = u64::from(waits) << (TIMER_VECTOR % 32);
            m.cpu_mut().words.insert(register, bit);
            m.timer(1, Some(asked));
            m.leaves();
            assert_eq!(took(&mut m), writes, "{asked}");
            // Left again with nothing asked in between: as it was.
            m.leaves();
            assert_eq!(took(&mut m), [], "{asked}");
        }
    }

    #[test]
    fn a_port_is_reached_unless_the_kernel_keeps_it() {
        let mut m = machine(1, &[]);
        assert_eq!(m.port_read(0x3f8, Width::One), Some(0x5a01));
        assert!(m.port_write(0x64, Width::Two, 0x1234));
        let reached = [
            Did::In(0x3f8, Width::One),
            Did::Out(0x64, Width::Two, 0x1234),
        ];
        assert_eq!(took(&mut m), reached);
        assert_eq!(m.kept_asked(), 0);
        // Kept ones are not touched, and that they were asked for is
        // counted; the last byte's port is asked about too.
        assert_eq!(m.port_read(0xcf5, Width::Four), None);
        assert!(!m.port_write(0xcf9, Width::One, 6));
        assert!(!m.port_write(0xffff, Width::Two, 0));
        assert_eq!(took(&mut m), []);
        assert_eq!(m.kept_asked(), 3);
    }

    /// An interrupt that waited and is gone is noticed: at once, where
    /// a host takes it back with the setting, and when the core leaves
    /// the next time, where it does so later. The timer is set again.
    #[test]
    fn a_timer_interrupt_that_a_host_takes_back_is_asked_for_again() {
        let register = MSRS + 0x820 + u64::from(TIMER_VECTOR / 32);
        let (set, off) = (Did::Msr(0x6e0, 1_030), Did::Msr(0x6e0, 0));
        for at_once in [true, false] {
            let mut m = machine(1, &[]);
            m.least = 30;
            m.cpu_mut().words.insert(MSRS + TIME, 1_000);
            let bit = 1 << (TIMER_VECTOR % 32);
            m.cpu_mut().words.insert(register, bit);
            m.cpu_mut().takes_back = at_once.then_some(register);
            m.timer(1, Some(990));
            m.leaves();
            if at_once {
                assert_eq!(m.taken_back(), 1);
                assert_eq!(took(&mut m), [set, off, set]);
                assert_eq!(m.timer, Timer::Set(990, 1_030));
                continue;
            }
            assert_eq!(took(&mut m), [set, off]);
            assert_eq!(m.timer, Timer::Waits(990));
            assert_eq!(m.taken_back(), 0);
            m.cpu_mut().words.insert(register, 0);
            m.leaves();
            assert_eq!(m.taken_back(), 1);
            assert_eq!(took(&mut m), [set]);
            assert_eq!(m.timer, Timer::Set(990, 1_030));
        }
    }

    /// The timer is never set for a count nearer than the least time
    /// ahead of the moment the core leaves: a program whose budget is
    /// shorter than the way out runs all the same (review finding
    /// C-B-16).
    #[test]
    fn a_timer_leaves_the_program_the_least_time() {
        for (asked, set) in [(100, 1_030), (1_029, 1_030), (1_030, 1_030), (5_000, 5_000)] {
            let mut m = machine(1, &[]);
            m.least = 30;
            m.cpu_mut().words.insert(MSRS + TIME, 900);
            m.timer(1, Some(asked));
            // The way out takes a hundred counts.
            m.cpu_mut().words.insert(MSRS + TIME, 1_000);
            m.leaves();
            assert_eq!(took(&mut m), [Did::Msr(0x6e0, set)], "{asked}");
            // Written once more to be stopped, whether its count has
            // passed or not: the processor may not have seen that yet.
            for now in [set - 1, set + 30] {
                m.cpu_mut().words.insert(MSRS + TIME, now);
                m.timer(1, None);
                assert_eq!(took(&mut m), [], "{asked}");
                m.leaves();
                assert_eq!(took(&mut m), [Did::Msr(0x6e0, 0)], "{asked}");
                m.timer(1, None);
                m.leaves();
                assert_eq!(took(&mut m), [], "{asked}");
                m.timer(1, Some(u64::MAX));
                m.leaves();
                let _ = took(&mut m);
            }
        }
    }

    /// A core told to look at its queue of ready threads gets the
    /// interrupt a record sends, and a core may ask it of itself: it
    /// has set its idle word and is about to halt.
    #[test]
    fn a_core_is_woken_by_the_interrupt_of_a_record_and_may_wake_itself() {
        let icr = |id: u64| Did::Msr(0x830, id << 32 | 0xf0);
        let mut m = machine(1, &[]);
        m.wake(0b111);
        assert_eq!(took(&mut m), [icr(0), icr(0x21), icr(0x1_0002)]);
        assert_eq!(m.broken(), None);
        m.wake(0b1000);
        assert_eq!(took(&mut m), []);
        assert_eq!(m.broken(), Some(Broken::WrongCore));
    }

    /// The answer of a call that waited goes where the thread's
    /// registers are: in the machine if the thread entered here and
    /// they have not left since, else where the thread keeps them.
    /// The status where the trap number was, what came where the
    /// capability was named, and nothing else is touched.
    #[test]
    fn the_answer_of_a_call_that_waited_is_written_where_the_registers_are() {
        // A thread, since what is delivered may be a message that
        // only a thread carries.
        let (mut k, root) = kernel();
        let name = |index| columen_core::SlotName { cnode: root, index };
        k.retype(
            name(columen_core::BOOT_UNTYPED_INDEX),
            columen_abi::ObjectType::Thread,
            0,
            &[name(3)],
        )
        .unwrap();
        let any = k.cap(k.slot(name(3)).unwrap()).unwrap().unwrap().object;
        let area = registers::area(k.mem(), any).unwrap().raw();
        let (rax, rdi) = (0u64, 7u64);
        // Another core's thread: nothing is written, and it is a
        // fault of whoever asked.
        let mut other = machine(0, &[]);
        other.deliver(k.mem(), 1, any, Ok(5));
        assert_eq!(took(&mut other), []);
        assert_eq!(other.broken(), Some(Broken::WrongCore));
        let mut m = machine(0, &[]);
        // Saved: two words of its area.
        m.deliver(k.mem(), 0, any, Ok(0xb175));
        assert_eq!(
            took(&mut m),
            [
                Did::Store(area + rax * 8, 0),
                Did::Store(area + rdi * 8, 0xb175)
            ]
        );
        let cancelled = u64::from(columen_abi::Error::Cancelled.raw());
        m.deliver(k.mem(), 0, any, Err(columen_abi::Error::Cancelled));
        assert_eq!(
            took(&mut m),
            [
                Did::Store(area + rax * 8, cancelled),
                Did::Store(area + rdi * 8, 0)
            ]
        );
        // In the machine: there, and no memory is written.
        let entered = Registers {
            general: core::array::from_fn(|i| 100 + i as u64),
            ..Default::default()
        };
        m.arrive(entered);
        m.deliver(k.mem(), 0, any, Ok(9));
        assert_eq!(took(&mut m), []);
        let now = *m.registers_mut().unwrap();
        let mut want = entered;
        want.general[0] = 0;
        want.general[7] = 9;
        assert_eq!(now, want);
        assert_eq!(m.broken(), None);
        // An answer the thread made went without what it carried,
        // or to nobody, and it has yet to be told: said beside the
        // status of whatever it is handed, an error too, and not
        // once there is nothing to tell (review findings C-IPC-5,
        // C-IPC-8).
        let status = |m: &mut Machine<Recorder>| m.registers_mut().unwrap().general[0];
        for (answered, marks) in [
            (
                Answered::WithoutCapabilities,
                columen_abi::REPLIED | columen_abi::CAPS_KEPT,
            ),
            (Answered::Nobody, columen_abi::ANSWER_LOST),
        ] {
            k.tell_later(any, answered).unwrap();
            m.deliver(k.mem(), 0, any, Ok(9));
            assert_eq!(status(&mut m), marks);
            m.deliver(k.mem(), 0, any, Err(columen_abi::Error::Cancelled));
            assert_eq!(status(&mut m), marks | cancelled);
        }
        k.tell_later(any, Answered::Whole).unwrap();
        m.deliver(k.mem(), 0, any, Err(columen_abi::Error::Cancelled));
        assert_eq!(status(&mut m), cancelled);
        assert_eq!((took(&mut m), m.broken()), (vec![], None));
    }

    #[test]
    fn a_few_pages_are_forgotten_one_by_one_and_more_by_loading_the_root_again() {
        let (k, any) = kernel();
        let mut m = machine(0, &[]);
        m.forget(k.mem(), 0, any, 0x40_0000, 12);
        assert_eq!(took(&mut m), [Did::Page(0x40_0000)]);
        m.forget(k.mem(), 0, any, 0x40_0000, 13);
        assert_eq!(took(&mut m), [Did::Page(0x40_0000), Did::Page(0x40_1000)]);
        // The most that goes page by page: every page of the range,
        // once each.
        m.forget(k.mem(), 0, any, 0x80_0000, 17);
        let pages: Vec<Did> = (0..32).map(|i| Did::Page(0x80_0000 + i * 4096)).collect();
        assert_eq!(took(&mut m), pages);
        // Beyond: everything goes, which covers any range.
        for bits in [18, 21, 30, 63, 64, 255] {
            m.forget(k.mem(), 0, any, 0x80_0000, bits);
            assert_eq!(took(&mut m), [Did::Root(KERNEL_ROOT)], "{bits}");
        }
        // Less than a page is the page.
        m.forget(k.mem(), 0, any, 0x80_0000, 3);
        assert_eq!(took(&mut m), [Did::Page(0x80_0000)]);
        m.forget_space(k.mem(), 0, any);
        assert_eq!(took(&mut m), [Did::Root(KERNEL_ROOT)]);
        assert_eq!(m.broken(), None);
    }

    #[test]
    fn nothing_is_done_for_another_core_and_the_machine_says_so() {
        let (k, any) = kernel();
        type Ask = fn(&mut Machine<Recorder>, &ArrayMem<8192>, Header);
        let asks: [Ask; 6] = [
            |m, mem, any| m.forget(mem, 1, any, 0, 12),
            |m, mem, any| m.forget_space(mem, 1, any),
            |m, mem, any| m.load_root(mem, 1, Some((any, any))),
            |m, mem, _| m.load_root(mem, 1, None),
            |m, mem, any| m.load_registers(mem, 1, any),
            |m, mem, any| m.unload_registers(mem, 1, Some(any)),
        ];
        for ask in asks {
            let mut m = machine(0, &[]);
            ask(&mut m, k.mem(), any);
            assert_eq!(m.broken(), Some(Broken::WrongCore));
            assert_eq!(took(&mut m), []);
        }
    }

    #[test]
    fn an_idle_core_and_a_refused_table_leave_the_kernels_own_table_loaded() {
        let (k, not_a_table) = kernel();
        let mut m = machine(2, &[]);
        m.load_root(k.mem(), 2, None);
        assert_eq!(took(&mut m), [Did::Root(KERNEL_ROOT)]);
        assert_eq!(m.broken(), None);
        // Something that has not the kernel's half in it is never
        // loaded: the kernel's own table is, and the machine stops.
        m.load_root(k.mem(), 2, Some((not_a_table, not_a_table)));
        assert_eq!(took(&mut m), [Did::Root(KERNEL_ROOT)]);
        assert!(matches!(
            m.broken(),
            Some(Broken::NoKernelHalf | Broken::BadObject)
        ));
        // What is loaded again afterwards is still the kernel's.
        m.forget_space(k.mem(), 2, not_a_table);
        assert_eq!(took(&mut m), [Did::Root(KERNEL_ROOT)]);
    }

    #[test]
    fn an_iommu_starts_with_every_device_blocked_before_it_is_on() {
        let mut m = machine(0, &[UNIT]);
        assert!(m.start_iommu(&UNIT));
        let did = took(&mut m);
        let on = did
            .iter()
            .position(|d| *d == Did::Store(UNIT.registers + 0x18, 0x100d))
            .unwrap();
        assert_eq!(on, did.len() - 1, "something is done after it is on");
        // All of the table, and all of it before.
        let table: Vec<(u64, u64)> = did[..on]
            .iter()
            .filter_map(|d| match d {
                Did::Store(at, word) if (UNIT.table..UNIT.table + (2 << 20)).contains(at) => {
                    Some((*at, *word))
                }
                _ => None,
            })
            .collect();
        assert_eq!(table.len(), 65536 * 4);
        for (i, (at, word)) in table.iter().enumerate() {
            assert_eq!(*at, UNIT.table + 8 * i as u64);
            assert_eq!(*word, amdvi::blocked()[i % 4]);
        }
        let words = &m.cpu().words;
        assert_eq!(words[&UNIT.registers], UNIT.table | 0x1ff);
        assert_eq!(words[&(UNIT.registers + 8)], UNIT.commands | 8 << 56);
        assert_eq!(words[&(UNIT.registers + 0x20)], 0, "an exclusion range");
        assert_eq!(words[&(UNIT.registers + 0x2000)], 0);
        assert_eq!(words[&(UNIT.registers + 0x2008)], 0);
        assert_eq!(words[&UNIT.answer], 0);
        // Every store went to the table, the answer word or a
        // register: nowhere else.
        for d in &did {
            let Did::Store(at, _) = d else {
                panic!("{d:?}")
            };
            assert!(
                (UNIT.table..UNIT.table + (2 << 20)).contains(at)
                    || *at == UNIT.answer
                    || (UNIT.events..UNIT.events + 4096).contains(at)
                    || (UNIT.seen..UNIT.seen + 48).contains(at)
                    || (UNIT.registers..UNIT.registers + 0x4000).contains(at),
                "{at:#x}"
            );
        }
        // An IOMMU that does not come on as told is not believed.
        let mut m = machine(0, &[UNIT]);
        m.cpu_mut().stuck.insert(UNIT.registers + 0x18, 0x1000);
        assert!(!m.start_iommu(&UNIT));
        // Nor one whose memory is not whole pages.
        let mut m = machine(0, &[]);
        let odd = Unit {
            commands: UNIT.commands + 8,
            ..UNIT
        };
        assert!(!m.start_iommu(&odd));
        assert!(!m
            .cpu()
            .did
            .contains(&Did::Store(UNIT.registers + 0x18, 0x100d)));
    }

    /// The units' logs are looked at whenever a wait is queued on
    /// them and whenever the machine is asked: a refused access is
    /// counted and said with its unit, a fault of a unit's own breaks
    /// the machine before the unit is asked for anything more
    /// (hardware layer design H5-10).
    #[test]
    fn the_units_logs_are_looked_at_with_every_wait_and_a_units_own_fault_breaks_the_machine() {
        let second = Unit {
            registers: 0xfeb9_0000,
            table: 0x7200_0000,
            commands: 0x7240_0000,
            answer: 0x7240_1008,
            events: 0x7240_2000,
            seen: 0x7240_1100,
            silent: false,
            every: 1000,
        };
        let log = |m: &mut Machine<Recorder>, unit: &Unit, at: u64, code: u64, device: u64| {
            let words = &mut m.cpu_mut().words;
            words.insert(unit.events + at, code << 60 | device);
            words.insert(unit.events + at + 8, 0x1234_5000);
            words.insert(unit.registers + 0x2018, at + 16);
        };
        let mut m = machine(0, &[UNIT, second]);
        assert_eq!(
            m.events(iommu::MOST_EVENTS, |_, _| panic!("nothing was logged")),
            0
        );
        assert!(took(&mut m).is_empty());
        // The second unit refused a device: said with the unit's
        // place, counted, and the unit told how far it was read.
        log(&mut m, &second, 0, 2, 0xa0);
        let mut said = Vec::new();
        assert_eq!(
            m.events(iommu::MOST_EVENTS, |unit, e| said
                .push((unit, e.kind, e.device, e.address))),
            1
        );
        assert_eq!(said, [(1, amdvi::Kind::Refused, 0xa0, 0x1234_5000)]);
        assert_eq!(m.seen().refused, 1);
        assert!(took(&mut m).contains(&Did::Store(second.registers + 0x2010, 16)));
        // A wait looks first: what the first unit logged meanwhile is
        // counted before the command is written.
        log(&mut m, &UNIT, 0, 2, 0xa8);
        m.device_wait(5);
        let did = took(&mut m);
        let read = did
            .iter()
            .position(|d| *d == Did::Store(UNIT.registers + 0x2010, 16))
            .unwrap();
        let asked = did
            .iter()
            .position(|d| matches!(d, Did::Store(at, _) if *at == UNIT.commands))
            .unwrap();
        assert!(read < asked);
        assert_eq!(m.seen().refused, 2);
        assert_eq!(m.broken(), None);
        // A log that was full: counted, started again, nothing broken.
        m.cpu_mut().words.insert(UNIT.registers + 0x2020, 1);
        assert_eq!(m.events(iommu::MOST_EVENTS, |_, _| {}), 0);
        assert_eq!(m.seen().overflows, 1);
        assert_eq!(m.broken(), None);
        m.cpu_mut().words.insert(UNIT.registers + 0x2020, 0);
        // The unit says it could not take a command: the machine is
        // broken.
        log(&mut m, &UNIT, 16, 5, 0);
        m.device_wait(6);
        assert_eq!(m.broken(), Some(Broken::UnitFault));
    }

    #[test]
    fn a_wait_is_one_command_at_the_tail_and_is_answered_when_the_iommu_says() {
        let tail = UNIT.registers + 0x2008;
        let head = UNIT.registers + 0x2000;
        let mut m = machine(0, &[UNIT]);
        m.device_wait(5);
        let command = amdvi::completion_wait(UNIT.answer, 5).unwrap();
        assert_eq!(
            took(&mut m),
            [
                Did::Store(UNIT.commands, command[0]),
                Did::Store(UNIT.commands + 8, command[1]),
                Did::Store(tail, 16),
            ]
        );
        // Not answered until the IOMMU has written the number.
        assert_eq!(m.answered(), 0);
        m.cpu_mut().words.insert(UNIT.answer, 5);
        assert_eq!(m.answered(), 5);
        // The next one goes behind it, and round the end of the buffer.
        m.cpu_mut().words.insert(head, 16);
        m.device_wait(6);
        assert_eq!(took(&mut m)[2], Did::Store(tail, 32));
        m.cpu_mut().words.insert(tail, 4096 - 16);
        m.device_wait(7);
        let did = took(&mut m);
        assert_eq!(
            did[0],
            Did::Store(UNIT.commands + 4080, 1 << 60 | UNIT.answer | 1)
        );
        assert_eq!(did[2], Did::Store(tail, 0));
        assert_eq!(m.answered(), 5);
        assert_eq!(m.broken(), None);
        // A buffer that stays full is a broken IOMMU: nothing is
        // written over a command it has not read.
        m.cpu_mut().words.insert(tail, 0);
        m.device_wait(8);
        assert_eq!(took(&mut m), []);
        assert_eq!(m.broken(), Some(Broken::CommandsFull));
    }

    #[test]
    fn with_several_iommus_all_are_asked_and_the_slowest_answers() {
        let second = Unit {
            registers: 0xfeb9_0000,
            table: 0x7200_0000,
            commands: 0x7240_0000,
            answer: 0x7240_1008,
            events: 0x7240_2000,
            seen: 0x7240_1100,
            silent: false,
            every: 1000,
        };
        let mut m = machine(0, &[UNIT, second]);
        m.device_wait(3);
        let did = took(&mut m);
        assert_eq!(did.len(), 6);
        assert!(did.contains(&Did::Store(UNIT.commands + 8, 3)));
        assert!(did.contains(&Did::Store(second.commands + 8, 3)));
        m.cpu_mut().words.insert(UNIT.answer, 3);
        assert_eq!(m.answered(), 0);
        m.cpu_mut().words.insert(second.answer, 2);
        assert_eq!(m.answered(), 2);
        m.cpu_mut().words.insert(second.answer, 3);
        assert_eq!(m.answered(), 3);
        // With none, nothing holds a device's translations: asked is
        // answered, and the processor is told nothing.
        let mut m = machine(0, &[]);
        assert_eq!(m.answered(), 0);
        m.device_wait(9);
        assert_eq!(m.answered(), 9);
        m.device_wait(4);
        assert_eq!(m.answered(), 9);
        assert_eq!(took(&mut m), vec![]);
    }

    /// What is kept of the functions, for a machine to read: two of
    /// group 3 behind the first unit, one of group 4.
    const FUNCTIONS: u64 = 0x7200_0000;
    fn with_functions(m: &mut Machine<Recorder>) {
        let kept = [
            iommu::Function {
                unit: 0,
                id: 0x0810,
                group: 3,
            },
            iommu::Function {
                unit: 0,
                id: 0x0900,
                group: 4,
            },
            iommu::Function {
                unit: 0,
                id: 0x0811,
                group: 3,
            },
        ];
        for (n, function) in kept.iter().enumerate() {
            m.cpu_mut()
                .words
                .insert(FUNCTIONS + 8 * n as u64, function.word());
        }
        m.functions = Some((FUNCTIONS, 3));
        m.cpu_mut().words.insert(UNIT.registers + 0x2000, 4096 - 16);
    }

    fn set(n: u16) -> GroupSet {
        let mut set = GroupSet::default();
        set[usize::from(n / 64)] |= 1 << (n % 64);
        set
    }

    #[test]
    fn forgetting_for_a_device_is_a_command_for_each_group_attached_to_the_domain() {
        let (k, any) = kernel();
        let mut m = machine(0, &[UNIT]);
        with_functions(&mut m);
        // No group attached: nothing a unit holds is of this domain.
        m.device_forget(k.mem(), any, &GroupSet::default(), 0x1000, 12);
        m.device_forget_domain(k.mem(), any, &GroupSet::default());
        assert_eq!(took(&mut m), []);
        // Group 3 is domain 4 to a unit.
        m.device_forget(k.mem(), any, &set(3), 0x1000, 12);
        let pages = amdvi::invalidate_pages(4, 0x1000, 12).unwrap();
        let tail = UNIT.registers + 0x2008;
        assert_eq!(
            took(&mut m),
            [
                Did::Store(UNIT.commands, pages[0]),
                Did::Store(UNIT.commands + 8, pages[1]),
                Did::Store(tail, 16),
            ]
        );
        let mut both = set(3);
        both[1] = 1;
        m.device_forget_domain(k.mem(), any, &both);
        let did = took(&mut m);
        let (first, second) = (amdvi::invalidate_domain(4), amdvi::invalidate_domain(65));
        assert_eq!(did[0], Did::Store(UNIT.commands + 16, first[0]));
        assert_eq!(did[3], Did::Store(UNIT.commands + 32, second[0]));
        assert_eq!(did.len(), 6);
        // Pages too are forgotten under the number of every group.
        m.device_forget(k.mem(), any, &both, 0x20_0000, 21);
        let did = took(&mut m);
        let first = amdvi::invalidate_pages(4, 0x20_0000, 21).unwrap();
        let second = amdvi::invalidate_pages(65, 0x20_0000, 21).unwrap();
        assert_eq!(did[0], Did::Store(UNIT.commands + 48, first[0]));
        assert_eq!(did[1], Did::Store(UNIT.commands + 56, first[1]));
        assert_eq!(did[3], Did::Store(UNIT.commands + 64, second[0]));
        assert_eq!(did.len(), 6);
        assert_eq!(m.broken(), None);
    }

    /// A unit that reads no commands any more: the entry may be
    /// written, but the unit was not told, and the machine says so
    /// instead of going on as if the device were where it was put.
    #[test]
    fn a_unit_that_takes_no_command_for_an_entry_is_a_broken_machine() {
        let (k, _) = kernel();
        let mut m = machine(0, &[UNIT]);
        with_functions(&mut m);
        // The unit's head stands just past the tail: the buffer is full.
        m.cpu_mut().words.insert(UNIT.registers + 0x2000, 16);
        m.cpu_mut().words.remove(&(UNIT.registers + 0x2008));
        m.device_set(k.mem(), 3, None);
        assert_eq!(m.broken(), Some(Broken::CommandsFull));
    }

    /// The first word of an entry says whether the device's addresses
    /// are translated and from where: it is written as a blocked one
    /// first and as the new one last, the unit is then told to read
    /// the entry again, each function of the group and no other, and
    /// last to forget what it holds under the group's number.
    #[test]
    fn a_groups_entries_are_written_blocked_first_and_the_units_told_in_order() {
        let (k, any) = kernel();
        let root = any.body(k.mem()).unwrap().raw();
        assert_eq!(
            root & 0xfff,
            0,
            "the test needs an object that begins a page"
        );
        let mut m = machine(0, &[UNIT]);
        with_functions(&mut m);
        let tail = UNIT.registers + 0x2008;
        let [blocked, ..] = amdvi::blocked();
        let entry = amdvi::translating(root, 4, 4).unwrap();
        assert_ne!(entry[0], blocked);
        for (to, [first, number, ..]) in [(Some((any, any)), entry), (None, amdvi::blocked())] {
            m.cpu_mut().words.remove(&tail);
            m.device_set(k.mem(), 3, to);
            let did = took(&mut m);
            let mut expected = Vec::new();
            let mut at = 0;
            for id in [0x0810u64, 0x0811] {
                let place = UNIT.table + id * 32;
                let read_again = amdvi::invalidate_entry(id as u16);
                expected.extend([
                    Did::Store(place, blocked),
                    Did::Store(place + 8, number),
                    Did::Store(place, first),
                    Did::Store(UNIT.commands + at, read_again[0]),
                    Did::Store(UNIT.commands + at + 8, read_again[1]),
                    Did::Store(tail, at + 16),
                ]);
                at += 16;
            }
            let forget = amdvi::invalidate_domain(4);
            expected.extend([
                Did::Store(UNIT.commands + at, forget[0]),
                Did::Store(UNIT.commands + at + 8, forget[1]),
                Did::Store(tail, at + 16),
            ]);
            assert_eq!(did, expected);
        }
        assert_eq!(m.broken(), None);
        // A group with no function: only the forgetting.
        m.device_set(k.mem(), 9, None);
        assert_eq!(took(&mut m).len(), 3);
        // A kept word that is no function's, or names a unit there is
        // none of: the machine stops and writes no entry.
        m.cpu_mut().words.insert(FUNCTIONS + 8, 7);
        m.device_set(k.mem(), 3, None);
        assert_eq!(m.broken(), Some(Broken::BadObject));
        let mut m = machine(0, &[UNIT]);
        with_functions(&mut m);
        let elsewhere = iommu::Function {
            unit: 1,
            id: 1,
            group: 3,
        };
        m.cpu_mut().words.insert(FUNCTIONS, elsewhere.word());
        m.device_set(k.mem(), 3, None);
        assert_eq!(m.broken(), Some(Broken::BadObject));
        assert!(!took(&mut m)
            .iter()
            .any(|d| matches!(d, Did::Store(at, _) if (UNIT.table..UNIT.commands).contains(at))));
    }
    const TABLES: u64 = 0x7300_0000;

    /// A handler's entries of its group's table name the handler's
    /// core by its number at the interrupt controller and the
    /// processor's vector for the kernel's, each entry in its own
    /// half of a word with the other half as it was; off, they
    /// refuse. A core a narrow entry cannot name, a machine without
    /// tables and an entry beyond the table are faults of the
    /// kernel's, and nothing is written for the first two.
    #[test]
    fn a_handlers_entries_name_its_core_and_vector_and_refuse_when_off() {
        use columen_core::Irq;
        let mut m = machine(0, &[UNIT]);
        m.interrupts = core::num::NonZeroU64::new(TABLES);
        let table = TABLES + 3 * 256;
        let other = 0x1111_2222_3333_4444u64;
        for word in 0..32 {
            m.cpu_mut().words.insert(table + 8 * word, other);
        }
        let span = Irq {
            group: 3,
            index: 4,
            count: 4,
            core: 1,
            vector: 5,
        };
        let entry = u64::from(amdvi::interrupt_entry(0x21, 0x35).unwrap());
        assert_eq!(entry, 0x0035_2101);
        m.irq_set(&span, true);
        let words = |m: &Machine<Recorder>| -> Vec<u64> {
            (0..32).map(|w| m.cpu().load_word(table + 8 * w)).collect()
        };
        let mut expected = vec![other; 32];
        expected[2] = entry << 32 | entry;
        expected[3] = entry << 32 | entry;
        assert_eq!(words(&m), expected);
        // One entry, the upper half of its word.
        let one = Irq {
            group: 3,
            index: 63,
            count: 1,
            core: 0,
            vector: 127,
        };
        m.irq_set(&one, true);
        expected[31] = 0x00af_0001 << 32 | (other & 0xffff_ffff);
        assert_eq!(words(&m), expected);
        // And the lower half beside it, which leaves the upper.
        let beside = Irq {
            index: 62,
            vector: 0,
            ..one
        };
        m.irq_set(&beside, true);
        expected[31] = 0x00af_0001 << 32 | 0x0030_0001;
        assert_eq!(words(&m), expected);
        m.irq_set(&span, false);
        expected[2] = 0;
        expected[3] = 0;
        assert_eq!(words(&m), expected);
        assert_eq!(m.broken(), None);
        // Nothing but the group's table was written.
        assert!(took(&mut m)
            .iter()
            .all(|d| matches!(d, Did::Store(at, _) if (table..table + 256).contains(at))));

        // The third core's number is beyond a narrow entry.
        let far = Irq { core: 2, ..span };
        m.irq_set(&far, true);
        assert_eq!(m.broken(), Some(Broken::BadObject));
        assert!(took(&mut m).is_empty());
        // Off needs no core's number.
        let mut m = machine(0, &[UNIT]);
        m.interrupts = core::num::NonZeroU64::new(TABLES);
        m.irq_set(&far, false);
        assert_eq!(m.broken(), None);
        // A core there is none of, a vector there is none of.
        for bad in [
            Irq { core: 3, ..span },
            Irq {
                vector: 128,
                ..span
            },
        ] {
            let mut m = machine(0, &[UNIT]);
            m.interrupts = core::num::NonZeroU64::new(TABLES);
            m.irq_set(&bad, true);
            assert_eq!(m.broken(), Some(Broken::BadObject), "{bad:?}");
            assert!(took(&mut m).is_empty());
        }
        // Beyond the table.
        let mut m = machine(0, &[UNIT]);
        m.interrupts = core::num::NonZeroU64::new(TABLES);
        let beyond = Irq {
            index: 63,
            count: 2,
            ..span
        };
        m.irq_set(&beyond, true);
        assert_eq!(m.broken(), Some(Broken::BadObject));
        // No tables.
        let mut m = machine(0, &[UNIT]);
        m.irq_set(&span, true);
        assert_eq!(m.broken(), Some(Broken::BadObject));
        assert!(took(&mut m).is_empty());
    }

    /// Kernel spec §7.5, in this layer: the log is told what the units
    /// refuse a group while a handler hears it and at no other time;
    /// what is read is noted for the group whose interrupt table the
    /// function's entry names, and for nobody else; the units' own
    /// interrupt finds it once, the holder's question takes the count.
    #[test]
    fn what_a_group_is_refused_is_noted_while_somebody_hears_it() {
        use columen_core::{Irq, NO_VECTOR, REFUSED};
        const FUNCTIONS: u64 = 0x7500_0000;
        const QUIET: u64 = 1 << 34;
        let second = Unit {
            registers: 0xfeb9_0000,
            table: 0x7200_0000,
            commands: 0x7240_0000,
            answer: 0x7240_1008,
            events: 0x7240_2000,
            seen: 0x7240_1100,
            silent: false,
            every: 1000,
        };
        let mut m = machine(0, &[UNIT, second]);
        m.interrupts = core::num::NonZeroU64::new(TABLES);
        let function = |unit, id, group| iommu::Function { unit, id, group };
        let list = [
            function(0, 0xa0, 3),
            function(1, 0xa0, 3),
            function(0, 0xa8, 3),
            function(0, 0xb0, 4),
        ];
        m.functions = Some((FUNCTIONS, 4));
        let entry = |f: &iommu::Function| {
            let table = if f.unit == 0 {
                UNIT.table
            } else {
                second.table
            };
            table + 32 * u64::from(f.id)
        };
        for (n, f) in (0u64..).zip(&list) {
            let table = iommu::interrupt_table(TABLES, f.group).unwrap();
            let words = &mut m.cpu_mut().words;
            words.insert(FUNCTIONS + 8 * n, f.word());
            words.insert(entry(f) + 8, QUIET | (u64::from(f.group) + 1));
            words.insert(entry(f) + 16, amdvi::looked_up(table).unwrap());
        }
        let seconds = |m: &Machine<Recorder>| list.map(|f| m.cpu().load_word(entry(&f) + 8));
        // An event at the end of a unit's log: a function's number,
        // and the flags of its access (bit 3 an interrupt, bit 5 a
        // write).
        let log = |m: &mut Machine<Recorder>, unit: &Unit, id: u64, flags: u64, address: u64| {
            let words = &mut m.cpu_mut().words;
            let at = *words.get(&(unit.registers + 0x2018)).unwrap_or(&0);
            words.insert(unit.events + at, 2 << 60 | flags << 48 | id);
            words.insert(unit.events + at + 8, address);
            words.insert(unit.registers + 0x2018, (at + 16) % 4096);
        };
        let hears = Irq {
            group: 3,
            index: REFUSED,
            count: 1,
            core: 0,
            vector: NO_VECTOR,
        };
        // Nobody hears yet, whatever is in the log.
        log(&mut m, &UNIT, 0xa0, 0, 0x1000);
        assert_eq!(m.units_spoke(), [0; 4]);
        assert_eq!(m.refusals(3), 0);
        // What is in it when it begins is not told either.
        log(&mut m, &second, 0xa0, 0, 0x2000);
        m.irq_set(&hears, true);
        assert_eq!(seconds(&m), [4, 4, 4, QUIET | 5]);
        assert_eq!(m.units_spoke(), [0; 4]);
        assert_eq!(m.refusals(3), 0);
        // Each unit was told to read each entry of its own again.
        let again = |id| amdvi::invalidate_entry(id)[0];
        let did = took(&mut m);
        let told = |unit: &Unit, id| {
            let place = unit.commands..unit.commands + 4096;
            let told =
                |d: &&Did| matches!(d, Did::Store(at, w) if place.contains(at) && *w == again(id));
            did.iter().filter(told).count()
        };
        assert_eq!(
            [
                told(&UNIT, 0xa0),
                told(&UNIT, 0xa8),
                told(&second, 0xa0),
                told(&UNIT, 0xb0),
                told(&second, 0xa8)
            ],
            [1, 1, 1, 0, 0]
        );
        // One of the group's by each unit, one of another group's, one
        // of nobody's, an interrupt: found by a wait on the units, and
        // the interrupt that comes for it still finds the group, once.
        log(&mut m, &second, 0xa0, 0, 0x3000);
        log(&mut m, &UNIT, 0xb0, 0, 0x4000);
        log(&mut m, &UNIT, 0xc0, 0, 0x5000);
        log(&mut m, &UNIT, 0xa0, 1 << 3, 0xfee0_0000);
        m.device_wait(9);
        took(&mut m);
        assert_eq!(m.units_spoke(), [1 << 3, 0, 0, 0]);
        // The mark is taken away before the log is read.
        let did = took(&mut m);
        let mark = Did::Store(UNIT.registers + 0x2020, 2);
        assert_eq!(did.iter().position(|d| *d == mark), Some(0));
        assert_eq!(m.units_spoke(), [0; 4]);
        log(&mut m, &UNIT, 0xa8, 1 << 5, 0x6008);
        assert_eq!(m.refusals(3), 2 | 0xa8 << 32 | 1 << 48);
        // Another between the two questions changes no answer.
        log(&mut m, &UNIT, 0xa0, 0, 0x7000);
        m.device_wait(10);
        assert_eq!(m.refused_address(3), 0x6008);
        assert_eq!(m.refusals(3), 1 | 0xa0 << 32);
        assert_eq!(m.refused_address(3), 0x7000);
        assert_eq!((m.refusals(3), m.refusals(4)), (0, 0));
        // What was answered is no news to anybody.
        assert_eq!(m.units_spoke(), [0; 4]);
        // A question reads all there is, as the interrupt does.
        for _ in 0..100 {
            log(&mut m, &UNIT, 0xa0, 0, 0x8000);
        }
        assert_eq!(m.refusals(3) & 0xffff_ffff, 100);
        // Where the group stands is another matter: a domain, or none.
        m.device_set(&ArrayMem::<1>::new(Phys::new(0).unwrap(), 0), 3, None);
        assert_eq!(seconds(&m), [0, 0, 0, QUIET | 5]);
        // Off and on again, by the storm rule and `Ack`: what was noted
        // stays for the question, what was logged between is nobody's.
        log(&mut m, &UNIT, 0xa0, 0, 0x8800);
        assert_eq!(m.units_spoke(), [1 << 3, 0, 0, 0]);
        m.irq_set(&hears, false);
        log(&mut m, &UNIT, 0xa0, 0, 0x8900);
        m.irq_set(&hears, true);
        assert_eq!(m.refusals(3), 1 | 0xa0 << 32);
        assert_eq!(m.refused_address(3), 0x8800);
        // Another holder begins with nothing.
        log(&mut m, &UNIT, 0xa0, 0, 0x8a00);
        m.irq_set(&hears, false);
        m.device_begins(3);
        assert_eq!(m.refusals(3), 0);
        m.irq_set(&hears, true);
        took(&mut m);
        // Off: what was logged before the units knew is nobody's.
        log(&mut m, &UNIT, 0xa0, 0, 0x9000);
        assert_eq!(m.refusals(3) & 0xffff_ffff, 1);
        log(&mut m, &UNIT, 0xa0, 0, 0x9000);
        m.irq_set(&hears, false);
        m.irq_forget(&hears);
        assert_eq!(seconds(&m), [QUIET, QUIET, QUIET, QUIET | 5]);
        assert_eq!(m.units_spoke(), [0; 4]);
        assert_eq!(m.refusals(3), 0);
        m.device_set(&ArrayMem::<1>::new(Phys::new(0).unwrap(), 0), 3, None);
        assert_eq!(seconds(&m), [QUIET, QUIET, QUIET, QUIET | 5]);
        assert_eq!(m.broken(), None);
    }

    /// However fast a device makes the unit interrupt, whether anybody
    /// is told and whatever they answer, only so many interrupts come
    /// in a time: then the unit's interrupt is off and whoever hears a
    /// group is told that something may be missing. A question turns it
    /// on when the time has passed, not before, and until then says that
    /// the unit cannot interrupt. It says too when a log was full, and
    /// where a unit has no interrupt at all.
    #[test]
    fn a_units_interrupts_are_bounded_by_time_whoever_is_told() {
        use columen_abi::refused::{LOST, SILENT};
        use columen_core::{Irq, NO_VECTOR, REFUSED};
        const FUNCTIONS: u64 = 0x7500_0000;
        const CONTROL: u64 = 0x18;
        const STATUS: u64 = 0x2020;
        let mut m = machine(0, &[UNIT]);
        m.interrupts = core::num::NonZeroU64::new(TABLES);
        m.functions = Some((FUNCTIONS, 2));
        for (n, group) in [(0u64, 3u16), (1, 4)] {
            let id = 0xa0 + u16::try_from(n).unwrap() * 8;
            let table = iommu::interrupt_table(TABLES, group).unwrap();
            let function = iommu::Function { unit: 0, id, group };
            let words = &mut m.cpu_mut().words;
            words.insert(FUNCTIONS + 8 * n, function.word());
            let entry = UNIT.table + 32 * u64::from(id);
            words.insert(entry + 16, amdvi::looked_up(table).unwrap());
        }
        let hears = Irq {
            group: 3,
            index: REFUSED,
            count: 1,
            core: 0,
            vector: NO_VECTOR,
        };
        m.irq_set(&hears, true);
        let register = |m: &Machine<Recorder>, at| m.cpu().load_word(UNIT.registers + at);
        // An interrupt of the unit's for a request no device may make
        // (code 8), or for a refused read (2).
        let speaks = |m: &mut Machine<Recorder>, code: u64, id: u64| {
            let words = &mut m.cpu_mut().words;
            let at = *words.get(&(UNIT.registers + 0x2018)).unwrap_or(&0);
            words.insert(UNIT.events + at, code << 60 | id);
            words.insert(UNIT.registers + 0x2018, (at + 16) % 4096);
            words.insert(UNIT.registers + STATUS, 2);
            m.units_spoke()
        };
        let most = iommu::MOST_AT_ONCE;
        let clock = |m: &mut Machine<Recorder>, now: u64| {
            m.cpu_mut().words.insert(MSRS + TIME, now);
        };
        m.cpu_mut().words.insert(UNIT.registers + CONTROL, 0x100d);
        // At the pace that is allowed they come for ever.
        for n in 1..=2 * most {
            clock(&mut m, 1_000_000 + 1000 * n);
            assert_eq!(speaks(&mut m, 8, 0xa8), [0; 4]);
        }
        assert_eq!(register(&m, CONTROL), 0x100d);
        // All at once: of those, one is used still. Whoever is told and
        // answers at once has no part in it.
        for n in 1..most - 1 {
            match n % 2 {
                0 => assert_eq!(speaks(&mut m, 8, 0xa8), [0; 4]),
                _ => {
                    assert_eq!(speaks(&mut m, 2, 0xa0), [1 << 3, 0, 0, 0]);
                    m.irq_set(&hears, true);
                    assert_eq!(m.refusals(3), 1 | 0xa0 << 32);
                }
            }
        }
        assert_eq!(register(&m, CONTROL), 0x100d);
        assert_eq!(speaks(&mut m, 8, 0xa8), [1 << 3, 0, 0, 0]);
        assert_eq!(register(&m, CONTROL), 0x1005);
        // Another unit's interrupt changes nothing of it, nor does a
        // log that is started again, a question or an answer.
        assert_eq!(speaks(&mut m, 2, 0xa0), [1 << 3, 0, 0, 0]);
        m.cpu_mut().words.insert(UNIT.registers + STATUS, 1);
        m.events(1, |_, _| {});
        let off = m.time();
        clock(&mut m, off + 1000 * most - 1);
        assert_eq!(m.refusals(4), SILENT);
        m.irq_set(&hears, true);
        assert_eq!(m.refusals(3), 1 | 0xa0 << 32 | LOST | SILENT);
        assert_eq!(register(&m, CONTROL), 0x1005);
        // Time does.
        clock(&mut m, off + 1000 * most);
        assert_eq!(m.refusals(3), 0);
        assert_eq!(register(&m, CONTROL), 0x100d);
        // A log that was full.
        m.units_spoke();
        m.cpu_mut().stuck.insert(UNIT.registers + STATUS, 3);
        assert_eq!(m.units_spoke(), [1 << 3, 0, 0, 0]);
        m.cpu_mut().stuck.clear();
        m.cpu_mut().words.insert(UNIT.registers + STATUS, 0);
        assert_eq!(m.refusals(3), LOST);
        assert_eq!(m.refusals(4), 0);
        // One with no interrupt.
        let unit = m.units[0].as_mut().unwrap();
        unit.silent = true;
        assert_eq!((m.refusals(3), m.refusals(4)), (SILENT, SILENT));
        assert_eq!(m.broken(), None);
    }

    /// Every unit is told to read the interrupt table again under
    /// each number the group's functions speak under, and under no
    /// other group's.
    #[test]
    fn the_units_are_told_to_read_a_groups_interrupt_table_again() {
        use columen_core::Irq;
        let mut m = machine(0, &[UNIT]);
        with_functions(&mut m);
        let tail = UNIT.registers + 0x2008;
        let irq = Irq {
            group: 3,
            index: 0,
            count: 1,
            core: 0,
            vector: 0,
        };
        m.irq_forget(&irq);
        let mut expected = Vec::new();
        for (n, id) in [0x0810u16, 0x0811].into_iter().enumerate() {
            let command = amdvi::invalidate_interrupts(id);
            let at = UNIT.commands + 16 * n as u64;
            expected.extend([
                Did::Store(at, command[0]),
                Did::Store(at + 8, command[1]),
                Did::Store(tail, 16 * (n as u64 + 1)),
            ]);
        }
        assert_eq!(took(&mut m), expected);
        m.irq_forget(&Irq { group: 9, ..irq });
        assert!(took(&mut m).is_empty());
        assert_eq!(m.broken(), None);
        // A kept word that is no function's.
        m.cpu_mut().words.insert(FUNCTIONS + 8, 7);
        m.irq_forget(&irq);
        assert_eq!(m.broken(), Some(Broken::BadObject));
    }

    /// What the interrupt controller has in service of the vectors
    /// for handlers, highest first, by the kernel's number; the
    /// processor's own vectors, the old controllers' and the
    /// kernel's are not such.
    #[test]
    fn the_controller_says_which_handler_vector_is_in_service() {
        let in_service = |vectors: &[u8]| {
            let mut m = machine(0, &[]);
            for v in vectors {
                let register = MSRS + 0x810 + u64::from(v / 32);
                let was = m.cpu().load_word(register);
                m.cpu_mut().words.insert(register, was | 1 << (v % 32));
            }
            let found = m.in_service();
            assert!(took(&mut m).is_empty());
            found
        };
        assert_eq!(in_service(&[]), None);
        assert_eq!(in_service(&[0x30]), Some(0));
        assert_eq!(in_service(&[0xaf]), Some(127));
        // The IOMMUs' own, after the last of them.
        assert_eq!(in_service(&[0xb0]), Some(UNITS));
        assert_eq!(in_service(&[0xb0, 0xaf]), Some(UNITS));
        assert_eq!(outside_vector(0xb1), None);
        assert_eq!(in_service(&[0x30, 0x41, 0x40]), Some(0x11));
        assert_eq!(in_service(&[0x5f, 0x60, 0x7f, 0x80]), Some(0x50));
        for other in [0u8, 0x1f, 0x20, 0x27, 0x2f, 0xb1, 0xbf, 0xef, 0xf0, 0xff] {
            assert_eq!(in_service(&[other]), None, "{other:#x}");
            assert_eq!(in_service(&[other, 0x33]), Some(3), "{other:#x}");
        }
        for v in 0x30..=0xafu8 {
            assert_eq!(in_service(&[v]), Some(v - 0x30));
            assert_eq!(handler_vector(u64::from(v)), Some(v - 0x30));
        }
        assert_eq!(handler_vector(0x2f), None);
        assert_eq!(handler_vector(0xb0), None);
        assert_eq!(handler_vector(0x130), None);
    }
}
