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
use columen_hal::descriptors::{vector, Frame};
use columen_hal::features::control::Registers;
#[cfg(feature = "test")]
use columen_hal::uart::Ports;
use columen_hal::uart::{Serial, COM1};
use columen_kernel::trap::{trap, Recover, Told, Trapped};
use columen_kernel::{Booted, Platform};
use core::fmt::Write;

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
    let Running {
        machine,
        serial,
        booted,
    } = running;
    let _ = writeln!(
        serial,
        "columen: on the boot core's own stack, below {:#x}",
        booted.facts.stack
    );
    #[cfg(feature = "test")]
    {
        machine.core.step();
        let _ = writeln!(serial, "columen: TEST after the single step");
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
    let _ = writeln!(serial, "columen: idle");
    #[cfg(feature = "test")]
    serial.ports_mut().write(emulator::EXIT, emulator::BOOTED);
    loop {
        machine.core.halt();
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

/// What the entry code calls at every exception and interrupt, with
/// what it saved. What happens is decided in `columen-kernel`.
// SAFETY: the name is the one the entry code calls
// (`columen_arch_x86_64::entry`), and no other symbol of the image
// has it. The entry code passes the address of the words it pushed
// on the stack it runs on, which nothing else names while this
// function runs.
#[unsafe(no_mangle)]
extern "sysv64" fn columen_trap(frame: &mut Frame) {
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
    let place = entered.recoverable();
    let recover = Recover {
        at: place.at,
        to: place.failed,
    };
    let mut serial = Serial::resume(entered.io(), COM1);
    match trap(frame, told, recover, &mut serial, cfg!(feature = "test")) {
        Trapped::Return => {}
        Trapped::Stop => {
            #[cfg(feature = "test")]
            serial.ports_mut().write(emulator::EXIT, emulator::STOPPED);
            loop {
                entered.halt();
            }
        }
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
