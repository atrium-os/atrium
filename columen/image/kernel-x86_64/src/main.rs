//! Columen's kernel image for x86-64.
//!
//! Four things are here and nothing else: the entry point the loader
//! jumps to, the machine as `columen-kernel` wants it, made of the
//! architecture crate's primitives, the function the entry code
//! calls at an exception or interrupt, and the panic handler. Each
//! use of `unsafe` is a name the linker or the entry code needs, or
//! a promise about the state the code was entered in; each is a row
//! in `columen/TRUSTED.md`.
#![no_std]
#![no_main]

use columen_arch_x86_64::entry::Entered;
use columen_arch_x86_64::{Core, Direct, Io};
use columen_hal::descriptors::{vector, Early, Frame};
use columen_hal::features::control::Registers;
#[cfg(feature = "test")]
use columen_hal::uart::Ports;
use columen_hal::uart::{Serial, COM1};
use columen_kernel::trap::{self, trap, Places, Told, Trapped};
use columen_kernel::{Booted, Platform};
use core::fmt::Write;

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
/// own stack.
struct Running {
    machine: Machine,
    serial: Serial<Io>,
    booted: Booted<Direct>,
    /// How far the test image's first program has come.
    #[cfg(feature = "test")]
    program: user::Program,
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
    // The one writer through the direct map is `columen-kernel`,
    // which writes through `Ram`, to the loaded top table's lower
    // half, and to the stacks and tables it takes for itself before
    // `Ram` is made.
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
    match columen_kernel::boot(&mut machine, &mut serial, handover) {
        Ok(booted) => {
            let top = booted.facts.stack;
            let mut running = Running {
                machine,
                serial,
                booted,
                #[cfg(feature = "test")]
                program: user::Program::default(),
            };
            // SAFETY: `top` is the top of the boot core's stack for
            // calls, which `columen_kernel::boot` mapped writable
            // with nothing mapped below it, looked at again in the
            // tables, and gave to nobody else. `running` stays where
            // it is, on the loader's stack, which stays mapped; this
            // function does nothing more.
            unsafe { Core::run_on(top, &mut running, on_own_stack) }
        }
        Err(_) => {
            let _ = writeln!(serial, "columen: stopped");
            #[cfg(feature = "test")]
            serial.ports_mut().write(emulator::EXIT, emulator::STOPPED);
            loop {
                machine.core.halt();
            }
        }
    }
}

/// The boot core after its boot, on the stack made for it.
extern "sysv64" fn on_own_stack(running: &mut Running) -> ! {
    {
        let Running {
            machine,
            serial,
            booted,
            ..
        } = &mut *running;
        let _ = writeln!(
            serial,
            "columen: on the boot core's own stack, below {:#x}",
            booted.facts.stack
        );
        #[cfg(feature = "test")]
        {
            let result = if extended_registers(machine, booted) {
                "ok"
            } else {
                "FAILED"
            };
            let _ = writeln!(serial, "COLUMEN-TEST refused-state {result}");
        }
        #[cfg(feature = "smoke-undefined")]
        {
            let _ = writeln!(serial, "columen: TEST next, an instruction that is none");
            machine.core.undefined();
            let _ = writeln!(serial, "columen: TEST FAILED the kernel went on after it");
        }
        #[cfg(feature = "smoke-overflow")]
        {
            let _ = writeln!(serial, "columen: TEST next, a stack that runs over");
            let depth = sink(0);
            let _ = writeln!(serial, "columen: TEST FAILED the stack had no end, {depth}");
        }
        #[cfg(not(feature = "test"))]
        let _ = (machine, booted);
    }
    #[cfg(feature = "test")]
    user::start(running);
    idle(&mut running.machine.core, &mut running.serial)
}

/// Nothing left to do on this core.
fn idle(core: &mut Core, serial: &mut Serial<Io>) -> ! {
    let _ = writeln!(serial, "columen: idle");
    #[cfg(feature = "test")]
    serial.ports_mut().write(emulator::EXIT, emulator::BOOTED);
    loop {
        core.halt();
    }
}

/// The extended registers, as a thread's are loaded and saved: the
/// first state loads; what was saved loads again; a saved area the
/// processor must refuse is refused, the kernel goes on, and the
/// first state loads after it.
#[cfg(feature = "test")]
fn extended_registers(machine: &mut Machine, booted: &Booted<Direct>) -> bool {
    use columen_hal::ram::Words;
    let facts = &booted.facts;
    let (Some(spare), mask) = (facts.spare, facts.extended.mask) else {
        return false;
    };
    let first = machine.core.restore(facts.first_state, mask);
    machine.core.save(spare, mask);
    let again = machine.core.restore(spare, mask);
    // No processor loads this: in the compacted form the word lacks
    // its mark, in the standard form it must be zero.
    let mut memory = machine.core.memory();
    memory.store(spare.wrapping_add(columen_hal::extended::FORMAT_WORD), 1);
    let refused = !machine.core.restore(spare, mask);
    let after = machine.core.restore(facts.first_state, mask);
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
            #[cfg(feature = "test")]
            {
                let (bases, exchanged) = (entered.bases(), entered.exchanged_base());
                // SAFETY: the word is zero until `user::start`
                // writes the address of the boot core's `Running`
                // there, which lives on the loader's stack for good,
                // and `start` leaves for the program at once:
                // nothing else names it from then on.
                if let Some(running) = unsafe { entered.kept::<Running>(own, frame) } {
                    if user::entered(running, frame, entry, told, bases, exchanged) {
                        return;
                    }
                    trap::stop(
                        frame,
                        told,
                        &mut serial,
                        "the test image's program went wrong",
                    );
                    stop(&mut entered, &mut serial);
                }
            }
            let _ = (entry, own);
            trap::stop(
                frame,
                told,
                &mut serial,
                "entry from user mode before there is any",
            );
            stop(&mut entered, &mut serial)
        }
    }
}

/// The first program a test image runs, before there is a root task
/// (step H3 (c)): a page of code and a page of stack mapped by hand
/// into the lower half of the loaded tables, entered through the
/// same way out every thread will take, and each of its entries
/// compared with what the processor and the entry code must make of
/// it.
#[cfg(feature = "test")]
mod user {
    use super::{idle, Running};
    use columen_arch_x86_64::Core;
    use columen_hal::descriptors::{flag, Frame};
    use columen_hal::paging::{self, bit, PAGE};
    use columen_hal::ram::Words;
    use columen_hal::registers::{self, Registers};
    use columen_kernel::trap::{Entry, Told};
    use core::fmt::Write;

    /// Where the program's code is, and its stack above it.
    const CODE: u64 = 0x1_0000;
    const STACK_TOP: u64 = CODE + 2 * PAGE;
    /// What the first call answers, which the program hands back in
    /// another register.
    const ANSWER: u64 = 0x1111;
    /// The base of GS the program gives itself.
    const KERNELS: u64 = 0xffff_8000_0000_0000;

    /// How far the program has come.
    #[derive(Default)]
    pub struct Program {
        step: u8,
    }

    /// Map the program and leave for it. Returns only if that could
    /// not be done.
    pub fn start(running: &mut Running) {
        let facts = running.booted.facts;
        let Some(spare) = facts.spare else { return };
        let mut memory = running.machine.core.memory();
        let page = |n: u64| spare.wrapping_add(n.wrapping_mul(PAGE));
        // Pages 1 to 3 are the three tables below the top one, page
        // 4 the code, page 5 the stack.
        for n in 1..=5 {
            for i in 0..PAGE / 8 {
                memory.store(page(n).wrapping_add(i * 8), 0);
            }
        }
        let program = running.machine.core.test_program();
        for (i, chunk) in (0u64..).zip(program.chunks_exact(8)) {
            let mut word = [0u8; 8];
            word.copy_from_slice(chunk);
            memory.store(page(4).wrapping_add(i * 8), u64::from_le_bytes(word));
        }
        let table = bit::PRESENT | bit::WRITE | bit::USER;
        let root = running.machine.core.root() & bit::ADDRESS;
        memory.store(root, page(1) | table);
        memory.store(page(1), page(2) | table);
        memory.store(page(2), page(3) | table);
        let first = CODE / PAGE;
        memory.store(
            page(3).wrapping_add(first * 8),
            page(4) | bit::PRESENT | bit::USER,
        );
        memory.store(
            page(3).wrapping_add((first + 1) * 8),
            page(5) | bit::PRESENT | bit::WRITE | bit::USER | bit::NO_EXECUTE,
        );
        running.machine.core.reload_root();
        let mut registers = Registers {
            instruction: CODE,
            ..Registers::default()
        };
        if let Some(stack) = registers.general.get_mut(registers::STACK) {
            *stack = STACK_TOP;
        }
        let Ok(frame) = registers::leave(&registers) else {
            return;
        };
        if !running.machine.core.set_bases(0, 0) {
            return;
        }
        let _ = writeln!(
            running.serial,
            "columen: TEST leaving for a program at {CODE:#x}"
        );
        // The last word of the call stack: where the entries find
        // what they work on.
        let kept = facts
            .stack_memory
            .wrapping_add(paging::CALL_PAGES * PAGE)
            .wrapping_sub(8);
        let address = core::ptr::from_mut(running).expose_provenance();
        memory.store(kept, u64::try_from(address).unwrap_or(0));
        // SAFETY: the frame is the hardware layer's for a program at
        // an address mapped just above with the user's bit at every
        // level, and a stack beside it. `running` is not used again
        // by this function or its caller, which do not go on: the
        // entries reach it through the word just written.
        unsafe { Core::leave(&frame) }
    }

    /// An entry from the program. `false` if it is not the one that
    /// had to come: the caller stops the machine.
    pub fn entered(
        running: &mut Running,
        frame: &mut Frame,
        entry: Entry,
        told: Told,
        (fs, gs): (u64, u64),
        exchanged: u64,
    ) -> bool {
        let serial = &mut running.serial;
        let step = running.program.step;
        // Into a thread's registers and back, as every way out will
        // go: the segments and flags restored are the hardware
        // layer's, not what was saved.
        let mut registers = registers::taken(frame, fs, gs);
        let rax = registers.general.first().copied().unwrap_or(0);
        let rbx = registers.general.get(3).copied().unwrap_or(0);
        let own_page = exchanged == running.booted.facts.page;
        let fault = |vector: u64, error: u64, address: u64| Entry::Fault {
            vector,
            error,
            address,
        };
        // After an instruction that faulted the program goes on at
        // the next multiple of 16.
        let next = (registers.instruction | 15).wrapping_add(1);
        let (name, good) = match step {
            0 => {
                let good = entry == Entry::Call && rax == 1 && registers.instruction == CODE + 7;
                if let Some(rax) = registers.general.first_mut() {
                    *rax = ANSWER;
                }
                ("call", good)
            }
            1 => {
                // The flags the processor saved have the trap flag;
                // the kernel ran without it.
                let good =
                    entry == Entry::Call && rbx == ANSWER && registers.flags & flag::TRAP != 0;
                ("call-with-trap-flag", good)
            }
            2 => {
                let good = entry == fault(1, 0, 0)
                    && told.debug & columen_hal::descriptors::debug::STEP != 0;
                registers.flags &= !flag::TRAP;
                ("user-single-step", good)
            }
            3 => {
                registers.instruction = next;
                // The vector, times eight, and "of the interrupt
                // table".
                ("int-0x80", entry == fault(13, 0x80 * 8 + 2, 0))
            }
            4 => {
                registers.instruction = next;
                ("privileged-instruction", entry == fault(13, 0, 0))
            }
            5 => {
                registers.instruction = next;
                // Refused for want of a segment, or not an
                // instruction at all on an AMD processor.
                (
                    "sysenter",
                    entry == fault(13, 0, 0) || entry == fault(6, 0, 0),
                )
            }
            6 => {
                // The program's base is still loaded, the kernel's
                // is where the call entry looks for it, and the
                // kernel got here without either.
                let good = entry == Entry::Call && rax == 6 && gs == KERNELS && own_page;
                ("user-gs-base", good)
            }
            7 => {
                // The program's flag is in what the processor saved
                // and goes back to it; the kernel ran without it,
                // or its way out would fault.
                let good =
                    entry == Entry::Call && rax == 7 && registers.flags & flag::NESTED_TASK != 0;
                ("call-with-nested-task-flag", good)
            }
            8 => {
                registers.instruction = next;
                // A read from user mode, of a page that is there or
                // is not.
                (
                    "kernel-read",
                    entry == fault(14, 5, paging::IMAGE) || entry == fault(14, 4, paging::IMAGE),
                )
            }
            9 => {
                registers.instruction = next;
                // Present, a write, from user mode.
                ("code-write", entry == fault(14, 7, CODE))
            }
            _ => {
                let good = entry == Entry::Call && rax == 10;
                ("last-call", good)
            }
        };
        let _ = writeln!(
            serial,
            "COLUMEN-TEST {name} {}",
            if good { "ok" } else { "FAILED" }
        );
        if !good {
            let _ = writeln!(
                serial,
                "columen: TEST step {step}: {entry:x?}, fs {fs:#x} gs {gs:#x}"
            );
            return false;
        }
        if step >= 10 {
            finish(running);
        }
        running.program.step = step.wrapping_add(1);
        match registers::leave(&registers) {
            Ok(back) => {
                *frame = back;
                true
            }
            Err(_) => false,
        }
    }

    /// The program is through: say how deep the call stack was
    /// used, take the program out of the tables, and idle.
    fn finish(running: &mut Running) -> ! {
        let facts = running.booted.facts;
        let mut memory = running.machine.core.memory();
        let words = paging::CALL_PAGES * PAGE / 8;
        let unused = (0..words)
            .take_while(|i| {
                memory.load(facts.stack_memory.wrapping_add(i * 8)) == paging::STACK_FILL
            })
            .count();
        let used = words.saturating_sub(u64::try_from(unused).unwrap_or(0)) * 8;
        let _ = writeln!(
            running.serial,
            "columen: TEST the call stack was used to a depth of {used} bytes of {}",
            words * 8
        );
        let root = running.machine.core.root() & bit::ADDRESS;
        memory.store(root, 0);
        running.machine.core.reload_root();
        idle(&mut running.machine.core, &mut running.serial)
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
