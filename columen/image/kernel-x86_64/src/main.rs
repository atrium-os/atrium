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

use columen_arch_x86_64::entry::Entered;
use columen_arch_x86_64::{Core, Direct, Io};
use columen_hal::descriptors::{vector, Early, Frame};
use columen_hal::features::control::Registers;
use columen_hal::registers;
#[cfg(feature = "test")]
use columen_hal::uart::Ports;
use columen_hal::uart::{Log, Serial, COM1};
use columen_hal::x86_64::{Cpu, Setup};
use columen_kernel::call::{self, Went};
use columen_kernel::first::{self, Cell};
use columen_kernel::trap::{self, trap, Entry, Places, Told, Trapped};
use columen_kernel::{Booted, Platform};
use core::fmt::Write;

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

impl columen_hal::extended::Extended for Machine {
    fn extended(&self) -> u64 {
        self.core.extended()
    }
    fn set_extended(&mut self, mask: u64) {
        self.core.set_extended(mask);
    }
}

impl Platform for Machine {
    type Words = Direct;
    fn words(&self) -> Direct {
        self.core.memory()
    }
    fn direct(&self) -> u64 {
        self.core.direct()
    }
    fn through_window(&self, at: u64) -> u64 {
        self.core.through_window(at)
    }
    fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4] {
        self.core.cpuid(leaf, subleaf)
    }
    fn random(&mut self) -> Option<u64> {
        self.core.random()
    }
    fn reload_root(&mut self) {
        self.core.reload_root();
    }
    fn entry(&self, vector: u8) -> u64 {
        self.core.entry(vector)
    }
    fn load_tables(&mut self, segments: u64, interrupts: u64) {
        self.core.load_tables(segments, interrupts);
    }
    fn calls(&self) -> columen_hal::syscall::Entries {
        self.core.calls()
    }
    fn seed(&mut self) -> Option<u64> {
        self.core.seed()
    }
    fn time(&self) -> u64 {
        self.core.time()
    }
    #[cfg(feature = "smoke")]
    fn waived(&self) -> &'static [columen_hal::features::Feature] {
        &columen_hal::features::SMOKE_WAIVED
    }
    fn spare(&self) -> bool {
        cfg!(feature = "test")
    }
}

/// The port an emulator ends the run on, and the two codes.
#[cfg(feature = "test")]
mod emulator {
    pub const EXIT: u16 = 0xf4;
    pub const BOOTED: u8 = 0x10;
    pub const STOPPED: u8 = 0x11;
}

/// What the boot made, for the code that goes on on the boot core's
/// own stack and for every entry from a program.
struct Running {
    hw: Hw,
    serial: Serial<Io>,
    booted: Booted<Direct>,
    /// The first cell, once it is built.
    cell: Option<Cell>,
    /// Where the test image's program goes on after the fault it
    /// said it would make.
    #[cfg(feature = "test")]
    expected: Option<u64>,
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
    // and the tables `columen_hal::paging` makes): ring 0, 64-bit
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
    // The machine of the boot core. The kernel numbers the
    // processors as the firmware lists them and takes the first for
    // the one that boots: that has to be this one.
    let mut ids = [0u32; 64];
    let count = booted.told.processor_count.min(ids.len());
    for (to, from) in ids.iter_mut().zip(booted.told.processors) {
        *to = from.apic;
    }
    let own =
        columen_hal::features::controller_id(|leaf, subleaf| machine.core.cpuid(leaf, subleaf));
    if ids.first() != Some(&own) {
        let _ = writeln!(
            serial,
            "columen: STOP the processor that boots has the number {own:#x}, and is not the first the firmware lists"
        );
        spin(&mut serial);
    }
    let facts = booted.facts;
    let setup = Setup {
        core: 0,
        cores: ids.get(..count).unwrap_or(&[]),
        kernel_root: machine.core.root(),
        mask: facts.extended.mask,
        fresh: facts.first_state,
        saved_word: facts.extended.saved_word(),
        barrier: facts.barrier,
        // No IOMMU is driven yet (H5).
        units: &[],
    };
    let Some(hw) = Hw::new(machine.core, &setup) else {
        let _ = writeln!(serial, "columen: STOP no machine for the boot core");
        spin(&mut serial)
    };
    let mut hw = hw;
    let mut booted = booted;
    // The first cell is built here, on the loader's stack: the
    // builder keeps lists of what it made, more than a core's own
    // stack is for.
    let cell = if booted.told.task.is_some() {
        let (words, direct) = (hw.cpu().memory(), hw.cpu().direct());
        match first::build_from(&mut booted, words, direct, &mut hw) {
            Ok(built) => {
                let _ = writeln!(
                    serial,
                    "columen: first cell built: {} capabilities, {} words of boot information, entry {:#x}",
                    built.objects, built.info_words, built.entry
                );
                Some(built)
            }
            Err(refused) => {
                let _ = writeln!(
                    serial,
                    "columen: STOP the first cell could not be built: {refused:?}"
                );
                stopped(hw.cpu_mut(), &mut serial)
            }
        }
    } else {
        let _ = writeln!(serial, "columen: the loader carried no first program");
        None
    };
    let mut running = Running {
        hw,
        serial,
        booted,
        cell,
        #[cfg(feature = "test")]
        expected: None,
    };
    // SAFETY: the address is the top of the boot core's stack for
    // calls, which `columen_kernel::boot` mapped writable with
    // nothing mapped below it, looked at again in the tables, and
    // gave to nobody else. `running` stays where it is, on the
    // loader's stack, which stays mapped; this function does nothing
    // more.
    unsafe { Core::run_on(facts.stack, &mut running, on_own_stack) }
}

/// The boot core after its boot, on the stack made for it.
extern "sysv64" fn on_own_stack(running: &mut Running) -> ! {
    {
        let Running {
            hw, serial, booted, ..
        } = &mut *running;
        let _ = writeln!(
            serial,
            "columen: on the boot core's own stack, below {:#x}",
            booted.facts.stack
        );
        #[cfg(feature = "test")]
        {
            let result = if extended_registers(hw.cpu_mut(), booted) {
                "ok"
            } else {
                "FAILED"
            };
            let _ = writeln!(serial, "COLUMEN-TEST refused-state {result}");
        }
        #[cfg(feature = "smoke-undefined")]
        {
            let _ = writeln!(serial, "columen: TEST next, an instruction that is none");
            hw.cpu_mut().undefined();
            let _ = writeln!(serial, "columen: TEST FAILED the kernel went on after it");
        }
        #[cfg(feature = "smoke-overflow")]
        {
            let _ = writeln!(serial, "columen: TEST next, a stack that runs over");
            let depth = sink(0);
            let _ = writeln!(serial, "columen: TEST FAILED the stack had no end, {depth}");
        }
        #[cfg(not(feature = "test"))]
        let _ = (hw, booted);
    }
    first_program(running);
    idle(running.hw.cpu_mut(), &mut running.serial)
}

/// Nothing left to do on this core.
fn idle(core: &mut Core, serial: &mut Serial<Io>) -> ! {
    serial.text("columen: idle\n");
    #[cfg(feature = "test")]
    serial.ports_mut().write(emulator::EXIT, emulator::BOOTED);
    loop {
        core.halt();
    }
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

/// Have the boot core run the first cell's thread, and leave for
/// it. Returns only if there is no first cell.
fn first_program(running: &mut Running) {
    let Running {
        hw,
        serial,
        booted,
        cell,
        ..
    } = &mut *running;
    let Some(built) = *cell else { return };
    let runs = booted.kernel.dispatch(0, hw, built.thread);
    let frame = match (runs, hw.broken()) {
        (Ok(true), None) => leave_for(hw, booted, built),
        _ => Err("it was not given the core"),
    };
    let frame = match frame {
        Ok(frame) => frame,
        Err(why) => {
            let _ = writeln!(
                serial,
                "columen: STOP the boot core cannot run the first program: {why} ({runs:?}, {:?})",
                hw.broken()
            );
            stopped(hw.cpu_mut(), serial)
        }
    };
    let _ = writeln!(
        serial,
        "columen: leaving for the first program at {:#x}",
        built.entry
    );
    // The last word of the call stack: where the entries find what
    // they work on.
    let kept = booted
        .facts
        .stack_memory
        .wrapping_add(columen_hal::paging::CALL_PAGES * columen_hal::paging::PAGE)
        .wrapping_sub(8);
    let address = core::ptr::from_mut(running).expose_provenance();
    running
        .hw
        .cpu_mut()
        .store_word(kept, u64::try_from(address).unwrap_or(0));
    // SAFETY: the frame is the hardware layer's for the thread the
    // kernel has this core run, in the address space the machine
    // loaded for it, which maps the program with the user's bit at
    // every level. `running` is not used again by this function or
    // its callers, which do not go on: the entries reach it through
    // the word just written.
    unsafe { Core::leave(&frame) }
}

/// What the entry code restores so that the cell's thread goes on,
/// with the two bases it has loaded.
fn leave_for(hw: &mut Hw, booted: &Booted<Direct>, cell: Cell) -> Result<Frame, &'static str> {
    let frame = hw
        .depart(booted.kernel.mem(), cell.thread)
        .map_err(|_| "its registers are none to leave with")?;
    let (fs, gs) = hw
        .registers_mut()
        .map_or((0, 0), |r| (r.fs_base, r.gs_base));
    if !hw.cpu_mut().set_bases(fs, gs) {
        return Err("its bases are no addresses");
    }
    Ok(frame)
}

/// An entry from the program. `Err` with the reason if the machine
/// has to stop; otherwise `frame` is what the entry code restores.
fn user(
    running: &mut Running,
    frame: &mut Frame,
    entry: Entry,
    (fs, gs): (u64, u64),
    exchanged: u64,
    serial: &mut Serial<Io>,
) -> Result<(), &'static str> {
    let Some(cell) = running.cell else {
        return Err("entry from user mode before there is any");
    };
    // The kernel got here without the base of GS, and its own is
    // where the call entry looks for it, whatever the program
    // loaded.
    if exchanged != running.booted.facts.page {
        return Err("the base the call entry exchanges is not the kernel's");
    }
    running.hw.arrive(registers::taken(frame, fs, gs));
    let cores = u32::try_from(running.booted.facts.processors).unwrap_or(u32::MAX);
    #[cfg(feature = "test")]
    let went = {
        let expected = &mut running.expected;
        call::entered(
            &mut running.booted.kernel,
            &mut running.hw,
            0,
            cores,
            entry,
            |r| test::call(r, serial, expected, cell.code),
        )
    };
    #[cfg(not(feature = "test"))]
    let went = {
        let _ = &serial;
        call::entered(
            &mut running.booted.kernel,
            &mut running.hw,
            0,
            cores,
            entry,
            |_| false,
        )
    };
    if running.hw.broken().is_some() {
        return Err("the machine did what it must not");
    }
    match went {
        Err(_) => return Err("the kernel found its own memory wrong"),
        Ok(Went::Unbuilt(what)) => return Err(what),
        Ok(Went::Idle) => finish(running),
        Ok(Went::Back) => {}
        Ok(Went::Fault(why)) => {
            // Faults are no messages yet and nobody would hear of
            // one: only a test image's program, which said it would
            // make it, goes on.
            #[cfg(feature = "test")]
            let goes_on = test::resume(&mut running.hw, &mut running.expected, why);
            #[cfg(not(feature = "test"))]
            let goes_on = {
                let _ = why;
                false
            };
            if !goes_on {
                return Err("the first program's fault, and nobody to hear of it yet");
            }
        }
    }
    *frame = leave_for(&mut running.hw, &running.booted, cell)?;
    Ok(())
}

/// The first program has left the core for good.
fn finish(running: &mut Running) -> ! {
    #[cfg(feature = "test")]
    {
        use columen_hal::paging::{CALL_PAGES, PAGE, STACK_FILL};
        let facts = running.booted.facts;
        let words = CALL_PAGES * PAGE / 8;
        let unused = (0..words)
            .take_while(|i| {
                running
                    .hw
                    .cpu()
                    .load_word(facts.stack_memory.wrapping_add(i * 8))
                    == STACK_FILL
            })
            .count();
        let used = words.saturating_sub(u64::try_from(unused).unwrap_or(0)) * 8;
        let serial = &mut running.serial;
        serial.text("columen: TEST the call stack was used to a depth of ");
        serial.decimal(used);
        serial.text(" bytes of ");
        serial.decimal(words * 8);
        serial.text("\n");
    }
    running
        .serial
        .text("columen: the first program left the core\n");
    idle(running.hw.cpu_mut(), &mut running.serial)
}

/// The extended registers, as a thread's are loaded and saved: the
/// first state loads; what was saved loads again; a saved area the
/// processor must refuse is refused, the kernel goes on, and the
/// first state loads after it.
#[cfg(feature = "test")]
fn extended_registers(core: &mut Core, booted: &Booted<Direct>) -> bool {
    use columen_hal::ram::Words;
    let facts = &booted.facts;
    let (Some(spare), mask) = (facts.spare, facts.extended.mask) else {
        return false;
    };
    let first = core.restore(facts.first_state, mask);
    core.save(spare, mask);
    let again = core.restore(spare, mask);
    // No processor loads this: in the compacted form the word lacks
    // its mark, in the standard form it must be zero.
    let mut memory = core.memory();
    memory.store(spare.wrapping_add(columen_hal::extended::FORMAT_WORD), 1);
    let refused = !core.restore(spare, mask);
    let after = core.restore(facts.first_state, mask);
    first && again && refused && after
}

/// Calls itself until the stack is used up. A smoke image shows with
/// it that below the stack is a page that is not mapped.
#[cfg(feature = "smoke-overflow")]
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
    let calls = entered.calls();
    let places = Places {
        restore: restore.at,
        refused: restore.failed,
        call: calls.call,
        call_32: calls.call_32,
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
    let core = columen_hal::paging::core_at(own, columen_hal::paging::MOST_CORES);
    match trap(
        frame,
        told,
        places,
        || entered.call_mask(),
        core,
        &mut serial,
        cfg!(feature = "test"),
    ) {
        Trapped::Return => {}
        Trapped::Stop => stop(&mut entered, &mut serial),
        Trapped::User(entry) => {
            let (bases, exchanged) = (entered.bases(), entered.exchanged_base());
            // SAFETY: the word is zero until `first_program` writes
            // the address of the boot core's `Running` there, which
            // lives on the loader's stack for good, and it leaves
            // for the program at once: nothing else names it from
            // then on.
            let why = match unsafe { entered.kept::<Running>(own, frame) } {
                Some(running) => {
                    match from_program(running, frame, entry, bases, exchanged, &mut serial) {
                        Ok(()) => return,
                        Err(why) => why,
                    }
                }
                None => "entry from user mode before there is any",
            };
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
    running: &mut Running,
    frame: &mut Frame,
    entry: Entry,
    bases: (u64, u64),
    exchanged: u64,
    serial: &mut Serial<Io>,
) -> Result<(), &'static str> {
    user(running, frame, entry, bases, exchanged, serial)
}

/// What only a test image's kernel does for its first program
/// (`columen_abi::test_image`): it says the program's lines, and has
/// it go on after a fault the program said it would make.
#[cfg(feature = "test")]
mod test {
    use super::Hw;
    use columen_abi::test_image::{EXPECT, NO_SUCH_TRAP, OUTSIDE, SAY, SAY_BYTES};
    use columen_abi::x86_64::{Register, CAPABILITY, FAULT, SAY as SAID_IN, TRAP};
    use columen_arch_x86_64::Io;
    use columen_hal::descriptors::flag;
    use columen_hal::registers::Registers;
    use columen_hal::uart::{Log, Serial};
    use columen_kernel::call::Why;

    fn register(r: &Registers, which: Register) -> u64 {
        r.general
            .get(usize::from(which.raw()))
            .copied()
            .unwrap_or(0)
    }

    /// A trap whose number the ABI does not know. Whether it is one
    /// of the test image's.
    ///
    /// `EXPECT` is answered only for an address in `code`, the part
    /// of the program's own image that is run: the kernel sends a
    /// program nowhere else, whatever the program asks. Any other
    /// address is a trap number that is none.
    pub fn call(
        r: &Registers,
        serial: &mut Serial<Io>,
        expected: &mut Option<u64>,
        code: (u64, u64),
    ) -> bool {
        match register(r, TRAP) {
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
                let text = line
                    .get(..used)
                    .and_then(|said| core::str::from_utf8(said).ok())
                    .unwrap_or("?");
                serial.text("COLUMEN-TEST ");
                serial.text(text);
                serial.text("\n");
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
            _ => false,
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
