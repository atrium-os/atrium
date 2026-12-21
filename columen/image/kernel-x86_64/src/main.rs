//! Columen's kernel image for x86-64.
//!
//! Three things are here and nothing else: the entry point the loader
//! jumps to, the machine as `columen-kernel` wants it, made of the
//! architecture crate's primitives, and the panic handler. The two
//! uses of `unsafe` are the entry point's name and the one promise
//! about the state the loader left; both are rows in
//! `columen/TRUSTED.md`.
#![no_std]
#![no_main]

use columen_arch_x86_64::{Core, Direct};
use columen_hal::features::control::Registers;
#[cfg(feature = "smoke")]
use columen_hal::uart::Ports;
use columen_hal::uart::{Serial, COM1};
use columen_kernel::Platform;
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
}

/// The port an emulator ends the run on, and the two codes.
#[cfg(feature = "smoke")]
mod emulator {
    pub const EXIT: u16 = 0xf4;
    pub const BOOTED: u8 = 0x10;
    pub const STOPPED: u8 = 0x11;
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
    // which writes through `Ram` and to the loaded top table's lower
    // half.
    let core = unsafe { Core::take(direct) };
    let mut serial = Serial::start(core.io(), COM1);
    let mut machine = Machine { core };
    // The words the image script looks for: in a smoke image, and in
    // no other.
    #[cfg(feature = "smoke")]
    let _ = writeln!(serial, "columen: SMOKE IMAGE, for an emulator only");
    let booted = columen_kernel::boot(&mut machine, &mut serial, handover);
    let _ = writeln!(
        serial,
        "columen: {}",
        if booted.is_ok() { "idle" } else { "stopped" }
    );
    #[cfg(feature = "smoke")]
    serial.ports_mut().write(
        emulator::EXIT,
        if booted.is_ok() {
            emulator::BOOTED
        } else {
            emulator::STOPPED
        },
    );
    #[cfg(not(feature = "smoke"))]
    let _ = serial.ports_mut();
    loop {
        machine.core.halt();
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
