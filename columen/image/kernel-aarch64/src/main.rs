//! Columen's kernel image for arm64, first steps (the note on arm64 §7,
//! step 4): the core comes in at EL2 or EL1, steps down to EL1 if it
//! must, writes the control registers the review made rules of (A64-1)
//! and reads each back, checks that PSCI answers from EL1 and that the
//! counter and the virtual timer work, and ends. Under `test` it ends
//! the run through Vaahana's test exit with status 0 when all held.
//!
//! The kernel proper comes in once `columen_kernel::Platform` is made of
//! `columen-arch-aarch64`'s primitives.
#![no_std]
#![no_main]

use columen_arch_aarch64::{Core, Frames, Id, Pl011, Sys};
use columen_hal::aarch64::control::{self, Control};
use columen_hal::aarch64::el2::{self, Conduit, Level};
use columen_hal::aarch64::registers::{self, Registers};
use columen_hal::aarch64::tables as rules;
use columen_hal::aarch64::{board, firmware};
use core::arch::global_asm;
use core::fmt::Write;

mod tables;

// The program EL0 runs: call 42, then call 43 if it is ever back.
global_asm!(
    ".pushsection .columen_user, \"ax\"",
    "mov x7, #42",
    "mov x0, sp",
    "svc #0",
    "mov x7, #43",
    "svc #0",
    "b .",
    ".balign 4096",
    ".popsection",
);

/// The serial line of the one machine this image knows.
fn serial() -> Pl011 {
    let base = usize::try_from(board::VAAHANA_PL011).unwrap_or(0);
    // SAFETY: Vaahana's arm64 board has its PL011 there, and the MMU is
    // off, so the address is reached as it is, as device memory. One
    // core runs and each line is written whole by one call, so no two
    // writers are ever at it together.
    unsafe { Pl011::at(base) }
}

macro_rules! say {
    ($($t:tt)*) => {{
        let _ = writeln!(serial(), $($t)*);
    }};
}

/// Where the image's entry goes once at EL1.
#[unsafe(no_mangle)]
extern "C" fn columen_aarch64_main(device_tree: u64, entered: u64) -> ! {
    // SAFETY: the entry calls this once, at EL1 with DAIF masked, on
    // the one core that runs; nothing else made a `Core`.
    let mut core = unsafe { Core::take() };
    let level = el2::level(entered);
    say!(
        "columen: arm64 kernel, entered at {}, device tree at {device_tree:#x}",
        match level {
            Level::One => "EL1",
            Level::Two => "EL2 and stepped down to EL1",
            Level::Other(_) => "an exception level it cannot run at",
        }
    );
    if let Level::Other(raw) = level {
        stop(
            &mut core,
            Conduit::Hvc,
            format_args!("CurrentEL was {raw:#x}"),
        );
    }
    // A kernel that entered at EL2 owns it: its PSCI goes by SMC.
    // Entered at EL2, the step left nothing there that answers, so the
    // firmware is at EL3 (or a hypervisor that takes `SMC`). Entered at
    // EL1 the conduit is assumed `HVC` until the description's `/psci`
    // `method` is read (review of ee86b8b4c, Low); the call below
    // stops the boot if the assumption is wrong.
    let conduit = if level == Level::Two {
        Conduit::Smc
    } else {
        Conduit::Hvc
    };
    // Kept for the vectors, in the kernel's own register.
    core.write(Sys::Tpidr, u64::from(conduit == Conduit::Smc));
    if !el2::conduit_reaches(level, conduit) {
        stop(
            &mut core,
            conduit,
            format_args!("the PSCI conduit does not reach firmware from here"),
        );
    }

    // A64-1 (b) and (c): the control registers written, then read back.
    core.write(Sys::Sctlr, control::sctlr(false));
    core.write(Sys::Cntkctl, control::CNTKCTL);
    let debug = core.id(Id::Dfr0);
    let monitors = control::has_pmu(debug);
    if monitors {
        core.write(Sys::Pmuserenr, control::PMUSERENR);
    }
    core.write(Sys::Mdscr, control::MDSCR);
    core.write(Sys::Cpacr, control::CPACR);
    let read = Control {
        sctlr: core.read(Sys::Sctlr),
        cntkctl: core.read(Sys::Cntkctl),
        pmuserenr: monitors.then(|| core.read(Sys::Pmuserenr)),
        mdscr: core.read(Sys::Mdscr),
        cpacr: core.read(Sys::Cpacr),
    };
    if let Some(wrong) = control::wrong(&read, control::has_trace(debug), false) {
        stop(
            &mut core,
            conduit,
            format_args!("a control register reads back wrong: {wrong:?} ({read:x?})"),
        );
    }
    say!(
        "columen: control registers as decided (SCTLR_EL1 {:#x})",
        read.sctlr
    );

    // PSCI, checked by calling it.
    // A conduit that reaches nothing is an undefined instruction, which
    // the vectors stop at; one that reaches the wrong thing answers
    // something that is no version.
    say!("columen: PSCI_VERSION by {conduit:?}");
    let answer = core.firmware(conduit, [firmware::PSCI_VERSION, 0, 0, 0]);
    if !firmware::version_usable(answer) {
        let why = if firmware::has_el3(core.id(Id::Pfr0)) {
            ""
        } else {
            "; this processor has no EL3"
        };
        stop(
            &mut core,
            conduit,
            format_args!("PSCI not reachable from EL1: PSCI_VERSION answered {answer:#x}{why}"),
        );
    }
    say!("columen: PSCI {}.{}", answer >> 16, answer & 0xffff);

    // The counter and the virtual timer, checked rather than trusted.
    let rate = core.id(Id::Cntfrq);
    let before = core.id(Id::Cntvct);
    core.write(Sys::CntvTval, firmware::timer_ahead(rate));
    // ENABLE, IMASK: the timer's state shows in ISTATUS without an
    // interrupt.
    core.write(Sys::CntvCtl, 0b11);
    let bound = before.saturating_add(firmware::timer_bound(rate));
    let mut fired = false;
    let mut after = before;
    while after < bound {
        if core.read(Sys::CntvCtl) & 0b100 != 0 {
            fired = true;
            break;
        }
        after = core.id(Id::Cntvct);
    }
    after = core.id(Id::Cntvct);
    core.write(Sys::CntvCtl, 0);
    if let Some(wrong) = firmware::time_wrong(rate, before, after, fired) {
        stop(
            &mut core,
            conduit,
            format_args!("the counter or timer: {wrong:?} (rate {rate}, {before} to {after})"),
        );
    }
    say!(
        "columen: counter at {rate} Hz; the virtual timer fired after {} counts",
        after.saturating_sub(before)
    );

    // The tables, the MMU and the caches.
    let (base, limit) = tables::frames();
    // SAFETY: the linker set this memory aside after the stack, for the
    // tables alone; no Rust value lives in it, and the MMU is off.
    let mut frames = unsafe { Frames::reserved(base, limit) };
    let root = match rules::make(&mut frames, &tables::layout()) {
        Ok(root) => root,
        Err(wrong) => stop(
            &mut core,
            conduit,
            format_args!("the first tables: {wrong}"),
        ),
    };
    core.write(Sys::Mair, rules::MAIR);
    core.write(Sys::Tcr, rules::tcr(core.id(Id::Mmfr0) & 0xf));
    core.load_root(&root);
    core.tables_changed();
    let (from, to) = tables::writable();
    // SAFETY: the tables just loaded map the image at its own address
    // (`tables::make`), and nothing was written with the caches on.
    unsafe { core.mmu_on(control::sctlr(true), from, to) };
    let read = core.read(Sys::Sctlr);
    if read != control::sctlr(true) {
        stop(
            &mut core,
            conduit,
            format_args!("SCTLR_EL1 reads back {read:#x} with the MMU on"),
        );
    }
    say!(
        "columen: MMU on, 4 KiB pages, 48-bit space, tables at {:#x}",
        root.address()
    );

    // To EL0, by the same cleaning every thread's registers get.
    let features = registers::Features::from_ids(core.id(Id::Pfr0), core.id(Id::Pfr1));
    let program = Registers {
        instruction: tables::USER_CODE,
        stack: tables::USER_STACK,
        state: registers::first_state(features),
        ..Registers::default()
    };
    let program = match registers::clean(&program, features) {
        Ok(program) => program,
        Err(refused) => stop(
            &mut core,
            conduit,
            format_args!("EL0's program refused: {refused:?}"),
        ),
    };
    say!(
        "columen: to EL0 at {:#x}, state {:#x} ({features:?})",
        program.registers().instruction,
        program.registers().state
    );
    core.to_el0(&program)
}

/// Stop loudly: say why, and end the run with a failure.
fn stop(core: &mut Core, conduit: Conduit, why: core::fmt::Arguments<'_>) -> ! {
    say!("columen: STOP: {why}");
    end(core, conduit, 1)
}

/// End the run: by the test exit in a test image, by `SYSTEM_OFF`
/// otherwise. Waits if neither returns.
fn end(core: &mut Core, conduit: Conduit, status: u64) -> ! {
    if cfg!(feature = "test") {
        let _ = core.firmware(conduit, [firmware::VAAHANA_TEST_EXIT, status, 0, 0]);
    } else {
        let _ = core.firmware(conduit, [firmware::SYSTEM_OFF, 0, 0, 0]);
    }
    say!("columen: halted");
    loop {
        core.wait();
    }
}

/// Where every exception goes: the vector's number, and for one taken
/// at EL2, 16 more.
#[unsafe(no_mangle)]
extern "C" fn columen_aarch64_fault(
    syndrome: u64,
    at: u64,
    address: u64,
    kind: u64,
    number: u64,
) -> ! {
    // SAFETY: the vectors call this with DAIF masked; the code that was
    // interrupted never runs again, so no other `Core` is in use.
    let mut core = unsafe { Core::take() };
    // A call from EL0 by SVC, to the lower level's synchronous vector.
    if kind == 8 && syndrome >> 26 == 0x15 {
        say!(
            "columen: back at EL1: SVC from EL0 at {:#x}, call {number}",
            at.saturating_sub(4)
        );
        say!("columen: first steps done");
        // The boot kept the conduit in TPIDR_EL1: 1 for SMC.
        let conduit = if core.read(Sys::Tpidr) == 1 {
            Conduit::Smc
        } else {
            Conduit::Hvc
        };
        end(&mut core, conduit, if number == 42 { 0 } else { 1 })
    }
    say!(
        "columen: STOP: exception {kind} (ESR {syndrome:#x}, class {:#x}, at {at:#x}, address {address:#x})",
        syndrome >> 26
    );
    loop {
        core.wait();
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    say!("columen: STOP: {info}");
    // SAFETY: as for a fault: what panicked never runs again.
    let mut core = unsafe { Core::take() };
    loop {
        core.wait();
    }
}
