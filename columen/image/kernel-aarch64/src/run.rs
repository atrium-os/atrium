//! The first program, built and run by the kernel proper's own calls
//! (`columen_kernel::first`, `columen_kernel::call`), when the loader
//! left its file (`/chosen`'s `linux,initrd-*`): this machine's half of
//! what an entry asks of the hardware ([`On`]). The kernel is kept
//! between entries in the memory the linker set aside for it
//! (`tables::kernel_state`), behind one lock for every core; what is a
//! core's own ([`Held`]) is in its state page, which only it writes
//! once it runs.

use crate::{
    end, keep_core_word, keep_word_of, shared_word, stop, tables, ANSWERS, ARRIVED, ASKS, CORE,
    DELTA, IN_STEP, MODE, MODE_KERNEL, OUT_OF_STEP, RETRY, STEP, THEIRS, WORD,
};
use columen_abi::test_image;
use columen_arch_aarch64::{
    own, Core, Direct, Frame, Id, Sys, INTERRUPTED, STATE_ROOT, STATE_SELF,
};
use columen_core::{
    GroupSet, Hardware, Header, Irq, Mem, NotShort, Phys, Short, THREAD_EXTENDED, THREAD_REGISTERS,
};
use columen_hal::aarch64::asid;
use columen_hal::aarch64::el2::Conduit;
use columen_hal::aarch64::fdt::CPUS;
use columen_hal::aarch64::firmware;
use columen_hal::aarch64::gic;
use columen_hal::aarch64::lines::{self as wires, Kind, Lines, Step, Steps};
use columen_hal::aarch64::registers::{self, Features, Registers, USER_END, WORDS};
use columen_hal::aarch64::timer::{self, Timer, Write as TimerWrite};
use columen_hal::aarch64::trap::{self, Again};
use columen_hal::ram::Words;
use columen_kernel::aarch64::boot::{Booted, Processors, Stopped};
use columen_kernel::call::{self, Enters, Entry, Interrupt, Went};
use columen_kernel::first;
use columen_kernel::others;
use columen_kernel::user::{Place, Registers as _};
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, Ordering};

/// What the kernel keeps between entries.
pub struct Kept {
    /// What one core at a time has.
    shared: Shared,
    /// Which core that is.
    lock: Lock,
}

/// What a core has while it holds the lock.
struct Shared {
    /// The kernel proper and what it was told at the boot, or why the
    /// boot stopped.
    booted: Result<Booted<Direct>, Stopped>,
    /// Whether each core's timer is set, or will be as it leaves: told
    /// under the lock, for the test image's end.
    armed: [bool; CPUS],
    /// The lines the description gave, where each stands and whose it
    /// is (`columen_hal::aarch64::lines`).
    lines: Lines,
}

/// A ticket lock: a core takes the next number and waits for it to be
/// served. With `DAIF` masked in the kernel, a core holds it only for
/// the entry it runs.
struct Lock {
    next: AtomicU32,
    serving: AtomicU32,
    /// The core that holds it, or held it last, written once it has it:
    /// for the line of a core that waited too long.
    holder: AtomicU32,
}

/// The lock, held: the shared state, until dropped.
struct Guard {
    shared: &'static mut Shared,
    lock: &'static Lock,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.lock.serving.fetch_add(1, Ordering::Release);
    }
}

/// Take the lock, waiting at most a second of the counter for it: a
/// core that waits longer stops the run, saying which core held it
/// (as x86-64's `take_lock`). Only with the MMU and caches on:
/// exclusives on memory that is not cacheable need not work.
fn lock(core: &Core) -> Guard {
    let place = place();
    // SAFETY: the linker's memory for `Kept`; only the field's place
    // is taken.
    let lock = unsafe { &raw const (*place).lock };
    // SAFETY: `keep` wrote the lock before any core could take it, and
    // only its atomics are used through this reference.
    let lock = unsafe { &*lock };
    // Relaxed: the number orders nothing; what the holder before
    // wrote is seen through `serving`, read with Acquire.
    let mine = lock.next.fetch_add(1, Ordering::Relaxed);
    let bound = core.id(Id::Cntfrq);
    if !crate::until(core, bound, || lock.serving.load(Ordering::Acquire) == mine) {
        // Relaxed: only for the line; nothing is read by it.
        let holder = lock.holder.load(Ordering::Relaxed);
        say!(
            "columen: core {} waited a second for the kernel's lock, which core {holder} holds",
            crate::core_word(CORE)
        );
        crate::halt("the kernel's lock was not let go");
    }
    // Relaxed: read only by a core's line above.
    lock.holder.store(
        u32::try_from(crate::core_word(CORE)).unwrap_or(u32::MAX),
        Ordering::Relaxed,
    );
    // SAFETY: as above.
    let shared = unsafe { &raw mut (*place).shared };
    // SAFETY: the lock is held: no other core has this reference until
    // the guard is dropped, and `keep` wrote what it refers to.
    let shared = unsafe { &mut *shared };
    Guard { shared, lock }
}

/// The bytes the linker sets aside for [`Kept`] (`kernel.ld`).
pub const KEPT_BYTES: usize = 0x2_0000;
const _: () = assert!(core::mem::size_of::<Kept>() <= KEPT_BYTES);
const _: () = assert!(core::mem::align_of::<Kept>() <= 4096);

/// Where [`Held`] is in a core's state page: after its words, before
/// what a core started by PSCI reads with its MMU off.
const HELD: u64 = 0x100;
const _: () = assert!(HELD == 0x100 && STATE_SELF == 0xff0);
const _: () = assert!(core::mem::size_of::<Held>() <= 0xff0 - 0x100);
const _: () = assert!(core::mem::align_of::<Held>() <= 0x100);

/// The core's own between entries.
struct Held {
    /// Its number in the kernel's numbering.
    core: u32,
    /// Every core's affinity, for the software interrupts.
    processors: Processors,
    /// The kernel's memory, written as the processor would (the
    /// registers a thread leaves the core with).
    words: Direct,
    /// What the processor has of what a thread's state may hold.
    able: Features,
    /// The registers of the thread on the core, while it is there.
    registers: Option<Registers>,
    /// A top table of zeros, for a core that runs no program.
    empty: u64,
    /// The interrupt taken and not yet ended.
    taken: Option<u32>,
    /// How many lines this core took late, for nobody (C-LN-11).
    late: u64,
    /// The fault last run again (C-SF-1).
    retry: trap::Retry,
    /// How many calls and answers went the short path on this core, for
    /// a test image to say the first of each.
    shorts: [u32; 2],
    /// The core's timer: what the kernel last asked is written as the
    /// last thing before the core leaves for a program or waits, so
    /// that the least lead is not spent on the kernel's own way out
    /// (review finding C-B-16, `Machine::leaves` on x86-64).
    timer: Timer,
    /// How the firmware is called, to end the run.
    conduit: Conduit,
}

/// The last thing before the core leaves for a program or waits: the
/// timer written as the kernel last asked, at least the least lead
/// ahead of now.
fn leaves(core: &mut Core, held: &mut Held) {
    let now = core.id(Id::Cntvct);
    match held.timer.leaves(now) {
        None => {}
        Some(TimerWrite::Off) => core.write(Sys::CntvCtl, 0),
        Some(TimerWrite::At(at)) => {
            core.write(Sys::CntvCval, at);
            core.write(Sys::CntvCtl, timer::ENABLE);
        }
    }
}

/// One entry's hardware: the core, and what it keeps.
struct On<'a> {
    core: &'a mut Core,
    held: &'a mut Held,
    /// The machine's lines, under the lock.
    lines: &'a mut Lines,
}

/// How long a line's switch waits for `GICD_CTLR.RWP` with the kernel's
/// lock held: a hundredth of a second (the counter's rate over this),
/// far more than the distributor takes, and short enough that the cores
/// waiting at the lock (a second) see this core stop and say why, not
/// stop first themselves.
const SETTLE_PARTS: u64 = 100;

impl On<'_> {
    /// The distributor told what switches line `number`, in order. A
    /// line that does not settle stops the machine: the next owner's
    /// safety rests on its being off.
    fn told(&mut self, number: u32, steps: &Steps) {
        let mut distributor = crate::frame(crate::DISTRIBUTOR.0, crate::DISTRIBUTOR.1);
        let bound = self.core.id(Id::Cntfrq) / SETTLE_PARTS;
        for step in steps.iter().flatten() {
            let done = match *step {
                Step::Write(w) => distributor.write(w.offset, w.value),
                Step::Route { offset, value } => distributor.write64(offset, value),
                Step::Settle => crate::until(self.core, bound, || {
                    distributor.read(gic::GICD_CTLR) & gic::RWP == 0
                }),
            };
            if !done {
                stop(
                    self.core,
                    self.held.conduit,
                    format_args!("line {number}: the distributor was not told {step:?}"),
                );
            }
        }
    }

    /// The serve interrupt to each core whose bit is set, this one
    /// too if it asks it of itself.
    fn serve(&mut self, cores: u64) {
        for n in 0..u32::try_from(CPUS).unwrap_or(0) {
            if cores >> n & 1 == 0 {
                continue;
            }
            let to = self.held.processors.mpidr(n);
            // `Processors::of` refuses a processor the software
            // interrupts cannot name, so none is dropped here; one that
            // were would leave a core asleep for good.
            match to.and_then(|mpidr| gic::sgi(mpidr, gic::SERVE)) {
                Some(value) => self.core.sgi(value),
                None => stop(
                    self.core,
                    self.held.conduit,
                    format_args!("the serve interrupt cannot name core {n} ({to:x?})"),
                ),
            }
        }
    }
}

/// This core's own, once written: by `begin` on the boot core, by
/// `start_others` for the others before they start.
fn held() -> &'static mut Held {
    let place: *mut Held = core::ptr::with_exposed_provenance_mut(
        usize::try_from(own().wrapping_add(HELD)).unwrap_or(0),
    );
    // SAFETY: the core's state page, which only this core uses once it
    // runs, mapped writable and aligned (asserted above); its entries
    // take this once each, with DAIF masked.
    unsafe { &mut *place }
}

/// The ASID of the space being loaded, as the kernel proper gave it
/// (`Header::space_number`): its own, or [`asid::SHARED`] when none
/// was free. One the space cannot say is taken as the shared one, which
/// is forgotten at every load and so mixes no two spaces. What it is
/// loaded and forgotten as is `asid::as_loaded`'s.
fn number<M: Mem>(mem: &M, space: Option<Header>) -> u8 {
    space
        .and_then(|space| space.space_number(mem).ok())
        .unwrap_or(0)
}

/// The thread's vector area in its object (`THREAD_EXTENDED`, the
/// page x86-64 keeps its extended registers in), as the direct map has
/// it.
fn vectors<M: Mem>(mem: &M, words: &Direct, thread: Header) -> Option<u64> {
    let at = thread.body(mem).ok()?.raw().checked_add(THREAD_EXTENDED)?;
    words.virtual_of(at, columen_arch_aarch64::VECTORS)
}

/// The thread's registers in its object, from its body.
fn area<M: Mem>(mem: &M, thread: Header) -> Option<u64> {
    thread
        .body(mem)
        .ok()
        .and_then(|body| body.raw().checked_add(THREAD_REGISTERS))
}

impl Hardware for On<'_> {
    fn interrupt(&mut self, cores: u64) {
        self.serve(cores);
    }
    // No ASIDs yet: every translation is forgotten, on every core.
    // What a mapping's entries held is forgotten on every core at the
    // table writer's order, by the space's number
    // (`columen_hal::aarch64::order::plan`): nothing is left for the
    // answer, and nothing here could hide a wrong number there.
    fn forget<M: Mem>(&mut self, _: &M, _: u32, _: Header, _: u64, _: u8) {}
    // A destroyed space has no order: each core forgets its number
    // itself.
    fn forget_space<M: Mem>(&mut self, mem: &M, _: u32, space: Header) {
        if cfg!(feature = "no-forget") {
            return;
        }
        let size = asid::Size::of(self.core.id(Id::Mmfr0));
        let what = asid::forget_space(number(mem, Some(space)), size);
        self.core.forget_number(what);
    }
    // No IOMMU on this board: no device is given to a program.
    fn device_forget<M: Mem>(&mut self, _: &M, _: Header, _: &GroupSet, _: u64, _: u8) {}
    fn device_forget_domain<M: Mem>(&mut self, _: &M, _: Header, _: &GroupSet) {}
    fn device_set<M: Mem>(&mut self, _: &M, _: u16, _: Option<(Header, Header)>) {}
    fn device_wait(&mut self, _: u64) {}
    fn load_root<M: Mem>(&mut self, mem: &M, _: u32, root: Option<(Header, Header)>) {
        let table = match root.map(|(_, r)| r.body(mem)) {
            None => self.held.empty,
            Some(Ok(table)) => table.raw(),
            Some(Err(_)) => self.held.empty,
        };
        let size = asid::Size::of(self.core.id(Id::Mmfr0));
        let number = number(mem, root.map(|(space, _)| space));
        // A plant's core keeps its translations on every load after its
        // first of a program's tables, even of a shared number: each
        // space keeps its number, so that only what the unmaps leave
        // undone is seen.
        #[cfg(feature = "no-forget")]
        if crate::core_word(crate::PLANT) != 0 {
            // SAFETY: as below.
            unsafe {
                self.core.load_program_root_keeping(asid::ttbr0(
                    table,
                    asid::as_loaded(number),
                    size,
                ))
            };
            return;
        }
        #[cfg(feature = "no-forget")]
        if table != self.held.empty {
            keep_core_word(crate::PLANT, 1);
        }
        let steps = asid::load(table, asid::as_loaded(number), self.held.empty, size);
        // SAFETY: the table is a top table the kernel's objects hold,
        // made by the core's rules for tables (user pages of memory it
        // gave), or the boot's page of zeros, which is every root the
        // steps write.
        unsafe { self.core.load_program_root(&steps) };
    }
    fn load_registers<M: Mem>(&mut self, mem: &M, _: u32, thread: Header) {
        // Its vector registers, every one: nothing of whoever ran here
        // before is left (review A64-14). A thread that is none stops
        // the machine, as no other state may be loaded in its place.
        match vectors(mem, &self.held.words, thread) {
            // SAFETY: the thread's vector area in its object, which the
            // kernel keeps for this and nothing else, under the map.
            Some(at) => unsafe { self.core.load_vectors(at) },
            None => stop(
                self.core,
                self.held.conduit,
                format_args!("the vector registers of a thread that is none"),
            ),
        }
        self.held.registers = area(mem, thread).and_then(|at| {
            let mut words = [0u64; WORDS];
            for (n, word) in (0u64..).zip(words.iter_mut()) {
                *word = mem
                    .load(Phys::new(at.checked_add(n.checked_mul(8)?)?)?)
                    .ok()?;
            }
            Some(Registers::from_words(&words))
        });
    }
    fn unload_registers<M: Mem>(&mut self, mem: &M, _: u32, into: Option<Header>) {
        // The vector registers go with the others, or nowhere: the next
        // load writes every one. A plant (`no-vector-save`) keeps them.
        if let Some(thread) = into.filter(|_| !cfg!(feature = "no-vector-save")) {
            match vectors(mem, &self.held.words, thread) {
                // SAFETY: as in `load_registers`, the area of the thread
                // whose registers these are.
                Some(at) => unsafe { self.core.save_vectors(at) },
                None => stop(
                    self.core,
                    self.held.conduit,
                    format_args!("the vector registers of a thread that is none"),
                ),
            }
        }
        let registers = self.held.registers.take();
        let (Some(r), Some(at)) = (registers, into.and_then(|t| area(mem, t))) else {
            return;
        };
        for (n, word) in (0u64..).zip(r.words()) {
            self.held
                .words
                .store(at.wrapping_add(n.wrapping_mul(8)), word);
        }
    }
    fn wake(&mut self, cores: u64) {
        self.serve(cores);
    }
    fn deliver<M: Mem>(
        &mut self,
        mem: &M,
        _: u32,
        thread: Header,
        answer: Result<u64, columen_abi::Error>,
    ) {
        // As `columen_hal::aarch64::deliver` puts it, which the
        // kernel's tests run.
        let (registers, words) = (self.held.registers.as_mut(), &mut self.held.words);
        let put =
            columen_hal::aarch64::deliver::deliver(mem, registers, thread, answer, |at, word| {
                words.store(at, word);
            });
        if let Err(lost) = put {
            stop(
                self.core,
                self.held.conduit,
                format_args!("an answer for a thread that is none: {lost:?}"),
            );
        }
    }
    // Noted; written by `leaves`.
    fn timer(&mut self, _: u32, at: Option<u64>) {
        self.held.timer.ask(at);
    }
    fn retime(&mut self, cores: u64) {
        self.serve(cores);
    }
    // The stack and the instruction are a program's addresses. The
    // state is not looked at here: `registers::resume` (and `clean`, on
    // the first way out) cuts it to what a program may set every time a
    // thread leaves for EL0, which is what makes any word safe. A change
    // that drops that cut must check the state here instead.
    fn registers_ok(words: &[u64]) -> bool {
        words.len() == WORDS
            && words
                .get(columen_abi::aarch64::STACK_WORD..=columen_abi::aarch64::INSTRUCTION_WORD)
                .is_some_and(|w| w.iter().all(|a| *a < USER_END))
    }
    // A line on for its handler, or off: by the arrival this core is
    // taking, which holds it, or by unbinding. Under the lock, as every
    // look at the table is. Nothing but a line is sent on arm64 yet.
    fn irq_set(&mut self, irq: &Irq, on: bool) {
        if !irq.of_line() {
            return;
        }
        let Some(number) = wire(irq.group, irq.index) else {
            stop(
                self.core,
                self.held.conduit,
                format_args!(
                    "line {} of group {} is none the description gave",
                    irq.index, irq.group
                ),
            );
        };
        let steps = if on {
            let Some(mpidr) = self.held.processors.mpidr(u32::from(irq.core)) else {
                stop(
                    self.core,
                    self.held.conduit,
                    format_args!("line {number} on for core {}, which is none", irq.core),
                );
            };
            self.lines.on(number, (irq.core, irq.vector), mpidr)
        } else {
            self.lines.off(number, self.held.taken == Some(number))
        };
        match steps {
            Ok(steps) => self.told(number, &steps),
            Err(why) => stop(
                self.core,
                self.held.conduit,
                format_args!("line {number} switched {on}: {why:?}"),
            ),
        }
    }
    fn irq_forget(&mut self, _: &Irq) {}
}

impl Enters for On<'_> {
    type Registers = Registers;
    fn able(&self) -> Features {
        self.held.able
    }
    fn time(&self) -> u64 {
        self.core.id(Id::Cntvct)
    }
    // A program cannot write the counter, nor its offset, at EL0.
    fn counter_stands(&mut self) -> bool {
        true
    }
    fn registers_mut(&mut self) -> Option<&mut Registers> {
        self.held.registers.as_mut()
    }
    // A test image says the first call and the first answer on each
    // core's short path, so that a check can show its switch was one.
    fn went_short(&mut self, went: Result<&Short, NotShort>) {
        let Ok(short) = went else { return };
        let answers = short.answers();
        let Some(n) = self.held.shorts.get_mut(usize::from(answers)) else {
            return;
        };
        if cfg!(feature = "test") && *n == 0 {
            say!(
                "columen: the first {} on the short path, core {}",
                if answers { "answer" } else { "call" },
                self.held.core
            );
        }
        *n = n.saturating_add(1);
    }
    fn runs_again(&mut self, asked: Option<(u64, u64, u64, bool)>) -> bool {
        let Some((thread, at, address, reaches)) = asked else {
            self.held.retry.other();
            return false;
        };
        match self.held.retry.judge(thread, at, address, reaches) {
            Again::Run => true,
            Again::Report => false,
            Again::Disagree => {
                say!(
                    "columen: the tables say yes and the processor no, {} times in a row at {at:#x}, address {address:#x}",
                    trap::MOST_IN_A_ROW
                );
                false
            }
        }
    }
    // Whole but for a line held, or off since it was taken
    // (`Lines::end`).
    fn handled(&mut self) {
        if let Some(number) = self.held.taken.take() {
            if cfg!(feature = "test") && self.lines.state(number) == Some(wires::State::Off) {
                say!("columen: line {number} was taken before it was unbound: its end a drop alone");
            }
            self.core.end(number, self.lines.end(number));
        }
    }
    fn path_stands(&mut self, _: u16) -> bool {
        true
    }
    fn answered(&self) -> u64 {
        0
    }
    fn port_read(&mut self, _: u16, _: columen_abi::ports::Width) -> Option<u32> {
        None
    }
    fn port_write(&mut self, _: u16, _: columen_abi::ports::Width, _: u32) -> bool {
        false
    }
    fn units_spoke(&mut self) -> GroupSet {
        GroupSet::default()
    }
    fn device_begins(&mut self, _: u16) {}
    fn refusals(&mut self, _: u16) -> u64 {
        0
    }
    fn refused_address(&mut self, _: u16) -> u64 {
        0
    }
}

/// What a test image's kernel answers for its program
/// (`columen_abi::test_image::SAY`): its line, said. Nothing else.
fn other(r: &Registers) -> bool {
    if !cfg!(feature = "test") || r.get(Place::Trap) != test_image::SAY {
        return false;
    }
    let mut line = [b'?'; 48];
    let count = usize::try_from(r.get(Place::Capability).min(test_image::SAY_BYTES)).unwrap_or(0);
    let bytes = columen_abi::aarch64::SAY.iter().flat_map(|which| {
        r.general
            .get(usize::from(which.raw()))
            .copied()
            .unwrap_or(0)
            .to_le_bytes()
    });
    for (place, byte) in line.iter_mut().zip(bytes).take(count) {
        if (0x20..0x7f).contains(&byte) {
            *place = byte;
        }
    }
    let text = line
        .get(..count)
        .and_then(|b| core::str::from_utf8(b).ok())
        .unwrap_or("?");
    say!("columen: EL0: {text}");
    true
}

/// A test image's device of lines alone (`line-device`): Vaahana's
/// second PL011, group 0's line 0, at SPI 6. Main Columen gives no line
/// until it drives the SMMU, as no device it may not see is handed out.
#[cfg(feature = "line-device")]
pub const LINE_DEVICE: (u64, u32) = (0x0b00_3000, 38);

/// The GIC's interrupt for line `index` of `group`, if the description
/// gave it.
fn wire(group: u16, index: u8) -> Option<u32> {
    #[cfg(feature = "line-device")]
    if (group, index) == (0, columen_core::FIRST_LINE) {
        return Some(LINE_DEVICE.1);
    }
    let _ = (group, index);
    None
}

/// Each group's lines, as the description says them: how many, and
/// which way each is raised.
#[cfg(feature = "line-device")]
const GIVEN: &[(u16, u32, Kind)] = &[(0, LINE_DEVICE.1, Kind::Level)];
#[cfg(not(feature = "line-device"))]
const GIVEN: &[(u16, u32, Kind)] = &[];

/// The lines the description gives: to the kept table, the edges'
/// settings to the distributor (every other interrupt is a level, and
/// every one is off), and each group's count to the kernel
/// (`Kernel::give_lines`). Once, on the boot core, after [`keep`] and
/// before another core or the first thread runs. The table is written
/// here, not by `keep`, whose frame is the boot's and has no room for
/// it.
#[inline(never)]
pub fn give(core: &mut Core, conduit: Conduit) {
    let place = place();
    // SAFETY: the linker's memory for `Kept`, mapped, aligned and
    // writable (`keep`); only the field's place is taken, and it is
    // written before any reference to `Shared` is made again: no other
    // core runs, and no entry has come.
    let table = unsafe { &raw mut (*place).shared.lines };
    // SAFETY: as above.
    unsafe { table.write(Lines::new()) };
    let guard = lock(core);
    let shared = &mut *guard.shared;
    let Ok(booted) = shared.booted.as_mut() else {
        return;
    };
    let mut count = [0u8; 1];
    for &(group, number, kind) in GIVEN {
        let place = count.get_mut(usize::from(group));
        let (Ok(()), Some(place)) = (shared.lines.give(number, kind), place) else {
            stop(core, conduit, format_args!("line {number} of group {group} cannot be given"));
        };
        *place = place.saturating_add(1);
    }
    let mut distributor = crate::frame(crate::DISTRIBUTOR.0, crate::DISTRIBUTOR.1);
    for w in shared.lines.config() {
        if !distributor.write(w.offset, w.value) {
            stop(core, conduit, format_args!("the lines' settings were not written"));
        }
    }
    // A test image's interrupt that no line is, left pending: off since
    // the boot, it must never come.
    #[cfg(feature = "pend-ungiven")]
    {
        const UNGIVEN: u32 = 40;
        let (word, bit) = (0x0200 + u64::from(UNGIVEN / 32) * 4, 1 << (UNGIVEN % 32));
        let _ = distributor.write(word, bit);
        let pending = distributor.read(word) & bit != 0;
        say!("columen: TEST interrupt {UNGIVEN}, which no line is, left pending: {pending}");
    }
    for (group, lines) in (0u16..).zip(count).filter(|(_, n)| *n != 0) {
        if let Err(fault) = booted.kernel.give_lines(group, lines) {
            stop(core, conduit, format_args!("group {group}'s {lines} lines: {fault:?}"));
        }
        say!("columen: group {group} has {lines} lines of its own");
    }
}

/// Where [`Kept`] is.
fn place() -> *mut Kept {
    core::ptr::with_exposed_provenance_mut(usize::try_from(tables::kernel_state()).unwrap_or(0))
}

/// What an interrupt this core took is, if it is a line: the vector of
/// its handler here, or late.
enum Taken {
    /// Not one of the lines given.
    NotLine,
    /// The vector of the line's last handler, which is this core's.
    Vector(u8),
    /// Ended already, for nobody.
    Late,
}

/// The line this core took (`held.taken`), looked up under the lock,
/// so that an unbinding on another core is either before it (the vector
/// then names nobody, `Arrived::Unbound`, and the end is a drop alone)
/// or after it (review C-LN-7).
///
/// A line whose last handler is another core's, or that had none, is
/// late (review C-LN-11): forwarded to this core before an unbinding
/// switched it off and taken after the record retired, the line since
/// bound again elsewhere. Nothing is owed for it. It is ended whole at
/// once, since it is active here and its next owner cannot have it
/// until it is deactivated, counted, and delivered to nobody. Only an
/// interrupt that no line is and nothing asked for stops the machine.
fn line_taken(core: &mut Core, held: &mut Held, lines: &Lines) -> Taken {
    let Some(t) = held.taken.filter(|t| lines.state(*t).is_some()) else {
        return Taken::NotLine;
    };
    match lines.taken(t) {
        Some((to, vector)) if u32::from(to) == held.core => Taken::Vector(vector),
        whose => {
            held.taken = None;
            core.end(t, gic::WHOLE);
            held.late = held.late.saturating_add(1);
            if cfg!(feature = "test") {
                say!(
                    "columen: line {t} taken late on core {}, its handler's {whose:?}: ended whole, for nobody ({} so far)",
                    held.core,
                    held.late
                );
            }
            Taken::Late
        }
    }
}

/// A test image's delay (`late-read`) of a fiftieth of a second before
/// the line's interrupt is taken at all, while it is the one pending
/// here: another core lets the line go and binds it again meanwhile.
fn before_read(core: &Core) {
    #[cfg(feature = "late-read")]
    if core.highest_pending() == Some(LINE_DEVICE.1) {
        let _ = crate::until(core, core.id(Id::Cntfrq) / 50, || false);
    }
    let _ = core;
}

/// A test image's delay (`late-take`) of a fiftieth of a second once
/// the line's interrupt is taken, before the lock: another core lets
/// the line go meanwhile.
fn before_lock(core: &Core, held: &Held) {
    #[cfg(feature = "late-take")]
    if held.taken == Some(LINE_DEVICE.1) {
        let _ = crate::until(core, core.id(Id::Cntfrq) / 50, || false);
    }
    let _ = (core, held);
}

/// What the boot makes, made where entries find it: written there by
/// the boot itself (its result is returned into this place), never
/// through a frame of the stack, where it would take a second 13 KiB.
/// The lock with it, free; the lines' table is written by [`give`]. Before
/// any other core starts.
pub fn keep(
    made: impl FnOnce() -> Result<Booted<Direct>, Stopped>,
) -> Result<&'static Booted<Direct>, Stopped> {
    let place = place();
    // SAFETY: the linker's memory for `Kept` alone (`kernel.ld`):
    // mapped, aligned, at least as large (asserted above); only the
    // fields' places are taken, nothing is read.
    let booted = unsafe { &raw mut (*place).shared.booted };
    // SAFETY: as above.
    let armed = unsafe { &raw mut (*place).shared.armed };

    // SAFETY: as above.
    let lock = unsafe { &raw mut (*place).lock };
    // SAFETY: as above, and writable; written once, at the boot,
    // before anything reads it, and before a second core runs.
    unsafe { booted.write(made()) };
    // SAFETY: as above.
    unsafe { armed.write([false; CPUS]) };

    // SAFETY: as above.
    unsafe {
        lock.write(Lock {
            next: AtomicU32::new(0),
            serving: AtomicU32::new(0),
            holder: AtomicU32::new(0),
        })
    };
    // SAFETY: as above, and written just now.
    match unsafe { &*booted } {
        Ok(booted) => Ok(booted),
        Err(why) => Err(*why),
    }
}

/// What every core's [`Held`] starts from.
#[derive(Clone)]
pub struct Start {
    /// The kernel's memory.
    pub words: Direct,
    /// What the processor has.
    pub able: Features,
    /// The page of zeros.
    pub empty: u64,
    /// The timer's least lead.
    pub least: u64,
    /// The firmware's conduit.
    pub conduit: Conduit,
    /// The processors.
    pub processors: Processors,
}

impl Start {
    fn held(&self, core: u32) -> Held {
        Held {
            core,
            processors: self.processors,
            words: self.words.clone(),
            able: self.able,
            registers: None,
            empty: self.empty,
            taken: None,
            late: 0,
            shorts: [0; 2],
            retry: trap::Retry::default(),
            timer: Timer::new(self.least),
            conduit: self.conduit,
        }
    }
}

/// The image's slot of core `n` (`tables::state_of`): the boot core's
/// is the first, the others' follow in the kernel's numbering.
fn slot(n: u32, boot: u8) -> usize {
    let n = usize::try_from(n).unwrap_or(usize::MAX);
    match n.cmp(&usize::from(boot)) {
        core::cmp::Ordering::Equal => 0,
        core::cmp::Ordering::Less => n.saturating_add(1),
        core::cmp::Ordering::Greater => n,
    }
}

/// Every core but this one started by PSCI's `CPU_ON`, one after
/// another, each awaited until the kernel has it: its state page
/// written first (its words, its [`Held`], and for its entry with the
/// MMU off its own link address and the kernel's top table) and cleaned
/// to memory, as what it reads before its MMU is on is read from there.
/// How many started.
pub fn start_others(core: &mut Core, start: &Start, delta: u64, rate: u64) -> usize {
    let conduit = start.conduit;
    let boot = start.processors.boot();
    let root = core.id(Id::Ttbr1) & 0x0000_ffff_ffff_f000;
    let entry = columen_arch_aarch64::start::secondary_start().wrapping_sub(delta);
    let mut started = 0;
    for n in 0..u32::try_from(start.processors.count()).unwrap_or(0) {
        if n == u32::from(boot) {
            continue;
        }
        let (Some(state), Some(mpidr)) =
            (tables::state_of(slot(n, boot)), start.processors.mpidr(n))
        else {
            stop(
                core,
                conduit,
                format_args!("no place for core {n}'s stacks"),
            );
        };
        for (word, value) in [
            (RETRY, 0),
            (RETRY + 1, 0),
            (RETRY + 2, 0),
            (RETRY + 3, 0),
            (DELTA, delta),
            (MODE, MODE_KERNEL),
            (WORD, crate::kept(conduit, 0)),
            (CORE, u64::from(n)),
            (ARRIVED, 0),
            (ASKS, 0),
            (ANSWERS, 0),
            (THEIRS, 0),
            (STEP, 0),
        ] {
            keep_word_of(state, word, value);
        }
        keep_word_of(state, STATE_SELF / 8, state);
        keep_word_of(state, STATE_ROOT / 8, root);
        let place: *mut Held = core::ptr::with_exposed_provenance_mut(
            usize::try_from(state.wrapping_add(HELD)).unwrap_or(0),
        );
        // SAFETY: that core's state page, mapped writable and aligned;
        // the core does not run yet, so nothing else uses it.
        unsafe { place.write(start.held(n)) };
        core.clean(state, 0x1000);
        let answer = core.firmware(
            conduit,
            [firmware::CPU_ON, mpidr, entry, state.wrapping_sub(delta)],
        );
        if answer != 0 {
            stop(
                core,
                conduit,
                format_args!(
                    "CPU_ON for core {n} ({mpidr:#x}) answered {}",
                    firmware::psci_answer(answer)
                ),
            );
        }
        // Waited for by the counter, answering the core's exchange of
        // counters meanwhile.
        let (asks, answers, theirs) = (
            shared_word(state, ASKS),
            shared_word(state, ANSWERS),
            shared_word(state, THEIRS),
        );
        let mine = &*core;
        let arrived = crate::until(mine, firmware::timer_bound(rate).saturating_mul(16), || {
            let asked = asks.load(Ordering::Acquire);
            // Relaxed: only this core writes `ANSWERS`.
            if asked != answers.load(Ordering::Relaxed) {
                theirs.store(mine.id(Id::Cntvct), Ordering::Release);
                answers.store(asked, Ordering::Release);
            }
            shared_word(state, ARRIVED).load(Ordering::Acquire) != 0
        });
        match shared_word(state, ARRIVED).load(Ordering::Acquire) {
            IN_STEP => {}
            OUT_OF_STEP => {
                let step = shared_word(state, STEP).load(Ordering::Acquire);
                stop(
                    core,
                    conduit,
                    format_args!(
                        "core {n} ({mpidr:#x}): its counter is not in step with the boot core's: {}",
                        Left(step)
                    ),
                )
            }
            _ => stop(
                core,
                conduit,
                format_args!(
                    "core {n} ({mpidr:#x}) did not arrive{}",
                    if arrived { "" } else { " within its time" }
                ),
            ),
        }
        started += 1;
    }
    started
}

/// A core started by PSCI, its control registers and its part of the
/// GIC set (`columen_aarch64_secondary`): the kernel told it has
/// started, its queue looked at, found empty, its idle word set, all
/// under the lock; then it waits.
pub fn arrives(core: &mut Core) -> ! {
    let held = held();
    let (n, conduit) = (held.core, held.conduit);
    // Its counter beside the boot core's, before the kernel has it: out
    // of step by more than a 65536th of a second (the part programs are
    // told), the boot stops (C-T-14, as x86-64's `others::Apart`). Only
    // now, with the MMU and caches on: the words are atomics.
    let apart = exchange(core, n);
    let rate = core.id(Id::Cntfrq);
    let bound = rate / others::STEP_PART;
    if let Err(left) = apart.in_step(bound) {
        let step = match left {
            others::Left::Counter(step) => step.unsigned_abs(),
            _ => u64::MAX,
        };
        shared_word(own(), STEP).store(step, Ordering::Release);
        shared_word(own(), ARRIVED).store(OUT_OF_STEP, Ordering::Release);
        loop {
            core.wait();
        }
    }
    let size = asid::Size::of(core.id(Id::Mmfr0));
    let steps = asid::load(held.empty, asid::SHARED, held.empty, size);
    // SAFETY: the boot's page of zeros, which maps nothing.
    unsafe { core.load_program_root(&steps) };
    // The entry's identity map goes with every translation of it, which
    // may be global and so no number's.
    core.tables_changed();
    let guard = lock(core);
    let Ok(booted) = guard.shared.booted.as_mut() else {
        stop(core, conduit, format_args!("a core arrived with no kernel"));
    };
    let k = &mut booted.kernel;
    let mut on = On {
        core: &mut *core,
        held: &mut *held,
        lines: &mut guard.shared.lines,
    };
    let idle = k
        .start_core(n)
        .and_then(|()| k.look_again(n, &mut on))
        .and_then(|_| k.is_idle(n));
    match idle {
        Ok(true) => say!(
            "columen: core {n} started by PSCI: its counter in step with the boot core's within {} counts after {} exchanges; the kernel has it, and it is idle",
            apart.may_be(),
            apart.made()
        ),
        other => stop(core, conduit, format_args!("core {n}'s start: {other:?}")),
    }
    drop(guard);
    shared_word(own(), ARRIVED).store(IN_STEP, Ordering::Release);
    waits(core, held)
}

/// The exchanges of counters with the boot core, as many as tell, at
/// most `others::STEP_EXCHANGES`, each waited for by the counter. A
/// `skew` test image's third core reads its counter a hundredth of a
/// second ahead.
fn exchange(core: &Core, n: u32) -> others::Apart {
    let rate = core.id(Id::Cntfrq);
    let bound = rate / others::STEP_PART;
    let shift = if cfg!(feature = "skew") && n == 2 {
        rate / 100
    } else {
        0
    };
    let state = own();
    let (asks, answers, theirs) = (
        shared_word(state, ASKS),
        shared_word(state, ANSWERS),
        shared_word(state, THEIRS),
    );
    let mut apart = others::Apart::new();
    for ask in 1..=u64::from(others::STEP_EXCHANGES) {
        let before = core.id(Id::Cntvct).wrapping_add(shift);
        asks.store(ask, Ordering::Release);
        let answered = crate::until(core, firmware::timer_bound(rate), || {
            answers.load(Ordering::Acquire) == ask
        });
        if !answered {
            break;
        }
        let count = theirs.load(Ordering::Acquire);
        apart.exchange(before, count, core.id(Id::Cntvct).wrapping_add(shift));
        if apart.enough(bound) {
            break;
        }
    }
    apart
}

/// How a core out of step is said: by how much, or that the exchanges
/// could not tell.
struct Left(u64);

impl core::fmt::Display for Left {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0 == u64::MAX {
            f.write_str("the exchanges could not tell")
        } else {
            write!(f, "{} counts apart at least", self.0)
        }
    }
}

/// The first cell built from the loader's file, and its thread run at
/// EL0. Entries from it go to [`entered`] from now on.
pub fn begin(core: &mut Core, start: &Start, direct: u64) -> ! {
    let n = u32::from(start.processors.boot());
    let conduit = start.conduit;
    let place: *mut Held = core::ptr::with_exposed_provenance_mut(
        usize::try_from(own().wrapping_add(HELD)).unwrap_or(0),
    );
    // SAFETY: this core's state page, mapped writable and aligned; no
    // entry has taken its `Held` yet.
    unsafe { place.write(start.held(n)) };
    keep_core_word(CORE, u64::from(n));
    keep_core_word(MODE, MODE_KERNEL);
    let held = held();
    let guard = lock(core);
    let Ok(booted) = guard.shared.booted.as_mut() else {
        stop(
            core,
            conduit,
            format_args!("no kernel to run the first program"),
        );
    };
    let mut on = On {
        core: &mut *core,
        held: &mut *held,
        lines: &mut guard.shared.lines,
    };
    // Every processor runs by now: `start_others` stopped the boot
    // where one did not. The first cell is told so.
    let count = start.processors.count();
    for told in booted.told.processors.iter_mut().take(count) {
        told.left = columen_abi::boot::left::RUNS;
    }
    match first::build_from(&mut *booted, start.words.clone(), direct, &mut on) {
        Ok(cell) => say!(
            "columen: first cell built: {} capabilities, {} words of boot information, entry {:#x}",
            cell.objects,
            cell.info_words,
            cell.entry
        ),
        Err(refused) => stop(
            core,
            conduit,
            format_args!("the first cell could not be built: {refused:?}"),
        ),
    }
    let mut on = On {
        core: &mut *core,
        held: &mut *held,
        lines: &mut guard.shared.lines,
    };
    match booted.kernel.look_again(n, &mut on) {
        Ok(true) => {}
        Ok(false) => stop(
            core,
            conduit,
            format_args!("the first cell's thread is not ready"),
        ),
        Err(fault) => stop(core, conduit, format_args!("the kernel's look: {fault:?}")),
    }
    // A test image sends every other core the serve interrupt once, as
    // a core that gave it something to look at would: it takes it in
    // its wait, looks, and finds nothing.
    if cfg!(feature = "test") {
        let others = (0..start.processors.count())
            .filter(|&c| c != usize::from(start.processors.boot()))
            .fold(0u64, |bits, c| {
                bits | 1u64
                    .checked_shl(u32::try_from(c).unwrap_or(64))
                    .unwrap_or(0)
            });
        on.serve(others);
    }
    let Some(first) = held.registers else {
        stop(
            core,
            conduit,
            format_args!("no registers for the first thread"),
        );
    };
    match registers::clean(&first, start.able) {
        Ok(clean) => {
            // Said under the lock, as every line of a core is once
            // others run.
            say!(
                "columen: the first program to EL0 at {:#x}, its tables loaded",
                clean.registers().instruction
            );
            drop(guard);
            leaves(core, held);
            core.to_el0(&clean)
        }
        Err(refused) => stop(
            core,
            conduit,
            format_args!("the first thread's registers: {refused:?}"),
        ),
    }
}

/// An entry from EL0 while the kernel proper runs the program: told to
/// `call::entered` under the lock, and what it made of it done.
pub fn entered(core: &mut Core, frame: &mut Frame, syndrome: u64, address: u64) {
    let held = held();
    let (n, conduit) = (held.core, held.conduit);
    let cores = u32::try_from(held.processors.count()).unwrap_or(1);
    held.registers = Some(frame.saved());
    let entry = if syndrome == INTERRUPTED {
        before_read(core);
        match core.take_interrupt() {
            Some(gic::VIRTUAL_TIMER) => {
                // The timer's condition cleared first, then the end
                // told as the kernel handled it (`gic::TIMER_END`).
                core.write(Sys::CntvCtl, 0);
                held.timer.fired();
                held.taken = Some(gic::VIRTUAL_TIMER);
                Entry::Interrupt(Interrupt::Timer)
            }
            Some(gic::SERVE) => {
                held.taken = Some(gic::SERVE);
                Entry::Interrupt(Interrupt::Serve)
            }
            Some(number) => {
                held.taken = Some(number);
                Entry::Interrupt(Interrupt::Unknown)
            }
            None => Entry::Interrupt(Interrupt::Gone),
        }
    } else if (syndrome >> 26) & 0x3f == trap::SVC {
        Entry::Call
    } else {
        match trap::entry(syndrome, frame.saved().instruction, address, 0) {
            trap::Entry::Fault {
                cause,
                error,
                address,
            } => Entry::Fault {
                vector: cause,
                error,
                address,
            },
            trap::Entry::Outside { .. } | trap::Entry::Trap => Entry::Call,
        }
    };
    before_lock(core, held);
    let mut guard = lock(core);
    // A line's interrupt is its handler's vector: looked up under the
    // lock, so that an unbinding on another core is either before it
    // (the vector then names nobody, `Arrived::Unbound`, and the end is
    // a drop alone) or after it (review C-LN-7).
    let entry = match (entry, line_taken(core, held, &guard.shared.lines)) {
        (Entry::Interrupt(Interrupt::Unknown), Taken::Vector(vector)) => {
            Entry::Interrupt(Interrupt::Outside(vector))
        }
        (Entry::Interrupt(Interrupt::Unknown), Taken::Late) => Entry::Interrupt(Interrupt::Gone),
        (entry, _) => entry,
    };
    let Ok(booted) = guard.shared.booted.as_mut() else {
        stop(core, conduit, format_args!("an entry with no kernel"));
    };
    let mut on = On {
        core: &mut *core,
        held: &mut *held,
        lines: &mut guard.shared.lines,
    };
    let mut went = call::entered(&mut booted.kernel, &mut on, n, cores, entry, |_, r| {
        other(r)
    });
    // A call that took something away waits until the cores that had
    // it loaded have forgotten it, which each does with the lock: it is
    // let go between looks, for at most a second of the counter, and
    // this core, with DAIF masked, takes no interrupt meanwhile (as
    // x86-64's loop after `call::entered`).
    let mut patience = None;
    let mut looks = 0u32;
    while let Ok(Went::Waiting(pending)) = went {
        looks = looks.saturating_add(1);
        drop(guard);
        let now = core.id(Id::Cntvct);
        let end = *patience.get_or_insert(now.saturating_add(core.id(Id::Cntfrq)));
        if now >= end {
            stop(
                core,
                conduit,
                format_args!("other cores did not forget what core {n}'s call took away"),
            );
        }
        core::hint::spin_loop();
        guard = lock(core);
        let Ok(booted) = guard.shared.booted.as_mut() else {
            stop(core, conduit, format_args!("an entry with no kernel"));
        };
        let mut on = On {
            core: &mut *core,
            held: &mut *held,
            lines: &mut guard.shared.lines,
        };
        went = call::waited(&mut booted.kernel, &mut on, n, cores, pending);
    }
    if cfg!(feature = "test") && looks > 0 {
        say!("columen: core {n}'s call waited for other cores to forget what it took away: the lock let go {looks} times");
    }
    let Ok(booted) = guard.shared.booted.as_mut() else {
        stop(core, conduit, format_args!("an entry with no kernel"));
    };
    let went = match went {
        Ok(Went::Fault(why)) => {
            let mut on = On {
                core: &mut *core,
                held: &mut *held,
                lines: &mut guard.shared.lines,
            };
            match call::faulted(&mut booted.kernel, &mut on, n, why) {
                Ok(told) => {
                    if told.unheard.is_some() {
                        say!("columen: the program's fault, which nobody hears: {why:?}");
                    }
                    told.went
                }
                Err(fault) => stop(
                    core,
                    conduit,
                    format_args!("the kernel's fault report: {fault:?}"),
                ),
            }
        }
        Ok(went) => went,
        Err(fault) => stop(core, conduit, format_args!("the kernel's entry: {fault:?}")),
    };
    if let Some(armed) = guard
        .shared
        .armed
        .get_mut(usize::try_from(n).unwrap_or(usize::MAX))
    {
        *armed = held.timer.will_be_set();
    }
    drop(guard);
    match went {
        Went::Back => match held.registers {
            Some(r) => {
                frame.set(&registers::resume(&r, held.able));
                leaves(core, held);
            }
            None => stop(
                core,
                conduit,
                format_args!("back to a thread with no registers"),
            ),
        },
        Went::Idle => waits(core, held),
        other => stop(
            core,
            conduit,
            format_args!("the kernel's entry went {other:?}"),
        ),
    }
}

/// What a look at the core found.
enum Next {
    /// A thread is on it: leave for it.
    Runs,
    /// Look again.
    Looks,
    /// Nothing for it: wait. Whether every core is idle with no timer
    /// set, as the test image ends.
    Halts(bool),
}

/// What a core that runs no thread does: it waits for an interrupt,
/// and tells the kernel of what came, in x86-64's order (`waits` in
/// its image): what was taken (the timer's, the serve interrupt), then
/// the time, `advance`, `expire`, the controller told, `serve_saying`,
/// `retimed`, all under the lock. Then it leaves for the thread the
/// kernel put on it, looks again, or waits. Interrupts stay masked from
/// the last look to `WFI`, which a pending one ends all the same: none
/// is lost between the two, and the idle word was set under the lock
/// by that last look, so a core that makes a thread ready for this one
/// after it sends the serve interrupt.
#[inline(never)]
fn waits(core: &mut Core, held: &mut Held) -> ! {
    let (n, conduit) = (held.core, held.conduit);
    let boot = n == u32::from(held.processors.boot());
    let cores = u32::try_from(held.processors.count()).unwrap_or(1);
    let mut said = false;
    loop {
        // Taken before the time is read: one that fires between the
        // two is not early.
        before_read(core);
        let taken = core.take_interrupt();
        let fired = taken == Some(gic::VIRTUAL_TIMER);
        if fired {
            // The condition cleared, then the interrupt ended once the
            // kernel has handled it.
            core.write(Sys::CntvCtl, 0);
            held.timer.fired();
        }
        held.taken = taken;
        let device = taken.filter(|t| *t != gic::VIRTUAL_TIMER && *t != gic::SERVE);
        before_lock(core, held);
        let guard = lock(core);
        // A device's interrupt is a line's, to its handler's vector here,
        // or late; anything else stops the machine.
        let vector = match (device, line_taken(core, held, &guard.shared.lines)) {
            (None, _) | (Some(_), Taken::Late) => None,
            (Some(_), Taken::Vector(vector)) => Some(vector),
            (Some(other), Taken::NotLine) => stop(
                core,
                conduit,
                format_args!(
                    "interrupt {other}, which the kernel did not ask for, where core {n} waits"
                ),
            ),
        };
        // Read with the lock held, as every count the kernel is told
        // (`Kernel::advance`): one read before it could be older than
        // what the holder before told.
        let now = core.id(Id::Cntvct);
        let shared = &mut *guard.shared;
        let Ok(booted) = shared.booted.as_mut() else {
            stop(core, conduit, format_args!("a wait with no kernel"));
        };
        let k = &mut booted.kernel;
        k.advance(now);
        let mut on = On {
            core: &mut *core,
            held: &mut *held,
            lines: &mut shared.lines,
        };
        let looked = (|| {
            if fired {
                k.expire(n, &mut on)?;
            }
            if let Some(vector) = vector.filter(|v| call::asked_for(k, *v)) {
                let whose = call::outside(k, &mut on, n, vector)?;
                on.handled();
                let spent = on.core.id(Id::Cntvct).saturating_sub(now);
                k.interrupt_cost(n, whose, spent)?;
            }
            on.handled();
            if fired {
                let spent = on.core.id(Id::Cntvct).saturating_sub(now);
                k.interrupt_cost(n, None, spent)?;
            }
            k.serve_saying(n, &mut on)?;
            k.retimed(n, &mut on)?;
            match k.thread_on(n)? {
                Some(_) => Ok(Next::Runs),
                None if k.is_idle(n)? => {
                    let mut all = true;
                    for c in 0..cores {
                        all &= k.is_idle(c)?;
                    }
                    Ok(Next::Halts(all))
                }
                None => k.look_again(n, &mut on).map(|_| Next::Looks),
            }
        })();
        if taken == Some(gic::SERVE) && cfg!(feature = "test") {
            say!("columen: core {n} took the serve interrupt in its wait, looked, and went on");
        }
        let armed = held.timer.will_be_set();
        if let Some(mine) = shared
            .armed
            .get_mut(usize::try_from(n).unwrap_or(usize::MAX))
        {
            *mine = armed;
        }
        let none_armed = !shared.armed.iter().any(|a| *a);
        match looked {
            Ok(Next::Runs) => {
                let Some(r) = held.registers else {
                    stop(
                        core,
                        conduit,
                        format_args!("a thread on the core with no registers"),
                    );
                };
                if said {
                    say!("columen: the core waited, and a thread is ready again");
                }
                drop(guard);
                leaves(core, held);
                core.to_el0(&registers::resume(&r, held.able))
            }
            Ok(Next::Looks) => drop(guard),
            Ok(Next::Halts(all)) => {
                if boot && all && none_armed {
                    // Nothing will wake any core: no thread anywhere,
                    // no timer set, and no device's interrupt is handed
                    // out yet. Once the GIC hands out SPIs, a core waits
                    // here too.
                    say!("columen: no thread runs on any core, and nothing is to wake one");
                    drop(guard);
                    leaves(core, held);
                    // Off, and nothing left asserted (review of
                    // 04bfe1a43, Low): a WFI here would not spin.
                    if core.read(Sys::CntvCtl) & timer::ENABLE != 0 || core.interrupt_pending() {
                        stop(
                            core,
                            conduit,
                            format_args!("the timer is not off, or an interrupt is pending"),
                        );
                    }
                    say!(
                        "columen: the timer is off and no interrupt is pending; it was raised to its least lead {} times",
                        held.timer.raised()
                    );
                    if cfg!(feature = "test") {
                        say!("columen: first program done");
                    }
                    end(core, conduit, 0)
                }
                if boot && !said && armed {
                    say!("columen: no thread runs on the core: it waits for its timer");
                    said = true;
                }
                drop(guard);
                leaves(core, held);
                core.wait();
            }
            Err(fault) => stop(
                core,
                conduit,
                format_args!("the kernel, where the core waits: {fault:?}"),
            ),
        }
    }
}
