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

use columen_abi::{aarch64, test_image};
use columen_arch_aarch64::{Core, Direct, Frame, Frames, Id, Pl011, Sys};
use columen_hal::aarch64::control::{self, Control};
use columen_hal::aarch64::el2::{self, Conduit, Level};
use columen_hal::aarch64::registers::{self, Registers};
use columen_hal::aarch64::tables as rules;
use columen_hal::aarch64::trap::{self, Entry};
use columen_hal::aarch64::{board, firmware};
use core::arch::global_asm;
use core::fmt::Write;

mod tables;

// The program EL0 runs, by the arm64 ABI (`columen_abi::aarch64`):
// says a line by the trap page, says it expects its next fault, makes an
// `SVC` outside the trap page, which comes back as that fault, says so,
// and waits with nothing to wait for. Any other end is a `BRK`.
global_asm!(
    ".pushsection .columen_user, \"ax\"",
    "movz x19, #{trap_low}",
    "movk x19, #{trap_high}, lsl #16",
    "adr x9, 10f",
    "bl 20f",
    "adr x0, 2f",
    "movz x7, #{expect_low}",
    "movk x7, #{expect_high}, lsl #16",
    "blr x19",
    "cbnz x7, 9f",
    "svc #0",
    "b 9f",
    // The fault, as EXPECT has it: the code, the state, the address.
    "2:",
    "cmp x7, #{outside}",
    "b.ne 9f",
    "adr x9, 11f",
    "bl 20f",
    // Sixteen traps more, each answered: the kernel's stack must be
    // where it began after every one.
    "mov x20, #16",
    "30:",
    "mov x7, #{yield_}",
    "blr x19",
    "cbnz x7, 9f",
    "subs x20, x20, #1",
    "b.ne 30b",
    "mov x7, #{wait}",
    "blr x19",
    "9:",
    "brk #1",
    // Say the 48 bytes at x9, as many as their first byte says.
    "20:",
    "mov x18, x30",
    "ldrb w0, [x9], #1",
    "ldp x1, x2, [x9]",
    "ldp x3, x4, [x9, #16]",
    "ldp x5, x6, [x9, #32]",
    "movz x7, #{say_low}",
    "movk x7, #{say_high}, lsl #16",
    "blr x19",
    "cbnz x7, 9b",
    "ret x18",
    ".balign 8",
    "10:",
    ".byte 26",
    ".ascii \"EL0 says hello by the trap\"",
    ".balign 8",
    ".space 48",
    "11:",
    ".byte 41",
    ".ascii \"an SVC outside the trap page came back...\"",
    ".balign 8",
    ".space 48",
    ".balign 4096",
    ".popsection",
    // The trap page: the one `SVC` and a `RET`, then `BRK #0`.
    ".pushsection .columen_trap, \"a\"",
    ".inst {svc}",
    ".inst {ret}",
    ".rept 1022",
    ".inst {fill}",
    ".endr",
    ".popsection",
    trap_low = const tables::USER_TRAP & 0xffff,
    trap_high = const tables::USER_TRAP >> 16,
    expect_low = const test_image::EXPECT & 0xffff,
    expect_high = const test_image::EXPECT >> 16,
    say_low = const test_image::SAY & 0xffff,
    say_high = const test_image::SAY >> 16,
    outside = const test_image::OUTSIDE,
    wait = const WAIT,
    yield_ = const YIELD,
    svc = const word(0),
    ret = const word(1),
    fill = const u32::from_le_bytes(aarch64::TRAP_PAGE_FILL),
);

/// `aarch64::FAULT`'s registers by number.
const FAULT: [usize; 3] = [7, 2, 4];
const _: () = assert!(matches!(
    aarch64::FAULT,
    [
        aarch64::Register::X7,
        aarch64::Register::X2,
        aarch64::Register::X4
    ]
));

/// `Trap::Wait`'s number.
const WAIT: u64 = 5;
/// `Trap::Yield`'s number.
const YIELD: u64 = 6;

/// The trap page's first and second instruction.
const fn word(which: u32) -> u32 {
    let [a, b, c, d, e, f, g, h] = aarch64::TRAP_PAGE_CODE;
    if which == 0 {
        u32::from_le_bytes([a, b, c, d])
    } else {
        u32::from_le_bytes([e, f, g, h])
    }
}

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
    core.write(Sys::Tpidr, kept(conduit, 0));
    core.write(Sys::Tpidrro, 0);
    if !el2::conduit_reaches(level, conduit) {
        stop(
            &mut core,
            conduit,
            format_args!("the PSCI conduit does not reach firmware from here"),
        );
    }

    // A64-1 (b) and (c): the control registers written, then read back.
    core.write_sctlr(control::sctlr(false));
    core.write(Sys::Cntkctl, control::CNTKCTL);
    let debug = core.id(Id::Dfr0);
    let monitors = control::has_pmu(debug);
    if monitors {
        core.write(Sys::Pmuserenr, control::PMUSERENR);
    }
    core.write(Sys::Mdscr, control::MDSCR);
    core.write(Sys::Cpacr, control::CPACR);
    let read = Control {
        sctlr: core.id(Id::Sctlr),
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
    core.write_mair(rules::mair());
    core.write_tcr(rules::tcr(core.id(Id::Mmfr0) & 0xf));
    core.load_root(&root);
    core.tables_changed();
    let (from, to) = tables::writable();
    // SAFETY: the tables just loaded map the image at its own address
    // (`tables::make`), and nothing was written with the caches on.
    unsafe { core.mmu_on(control::sctlr(true), from, to) };
    let read = core.id(Id::Sctlr);
    if read != control::sctlr(true).value() {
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

    // The kernel's memory as `columen_hal::ram` reaches it, and each
    // `Order` kept once, under the boot's tables.
    words(&mut core, conduit);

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

/// `Direct` over the boot's identity map: a word written and read back
/// in the last frame set aside (the tables take the others), and every
/// `Order` done once, the instructions each takes run under Vaahana.
fn words(core: &mut Core, conduit: Conduit) {
    use columen_core::{Order, Phys};
    use columen_hal::ram::Words;
    let (base, end) = tables::frames();
    // SAFETY: the boot's tables map every address of the image, the
    // frames' among them, to itself as normal memory, readable and
    // writable; the last frame holds no table and no Rust object.
    let mut direct = unsafe { Direct::mapped(0, end) };
    let spare = end.saturating_sub(8);
    direct.store(spare, 0x00c0_1a3e_4a7c_a64e);
    let read = direct.load(spare);
    let beyond = direct.load(end);
    let (Some(at), Some(user)) = (Phys::new(base), Phys::new(tables::layout().user)) else {
        stop(core, conduit, format_args!("the frames are at no address"));
    };
    for what in [
        Order::BeforeEntries,
        Order::Stored { at, count: 1 },
        Order::InTurn,
        Order::Cleared {
            at,
            count: 1,
            range: Some((0x7000_0000, 12)),
        },
        Order::Cleared {
            at,
            count: 1,
            range: None,
        },
        Order::Code {
            at: user,
            bytes: 4096,
        },
    ] {
        direct.order(what);
    }
    if read != 0x00c0_1a3e_4a7c_a64e || beyond != u64::MAX || direct.refused() != 1 {
        stop(
            core,
            conduit,
            format_args!("Direct read {read:#x} back, and {beyond:#x} beyond it"),
        );
    }
    say!("columen: Words: a word through Direct, and each Order kept");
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
    say!(
        "columen: STOP: exception {kind} (ESR {syndrome:#x}, class {:#x}, at {at:#x}, address {address:#x}, x7 {number:#x})",
        syndrome >> 26
    );
    loop {
        core.wait();
    }
}

/// What the kernel keeps in `TPIDR_EL1`, its own word that EL0 cannot
/// read: the conduit in bit 0 (1 for `SMC`), and where the program goes
/// on at its next fault if it said it expects one (`test_image::EXPECT`),
/// an instruction's address, so a multiple of 4; 0 for none.
const fn kept(conduit: Conduit, expect: u64) -> u64 {
    let smc = if matches!(conduit, Conduit::Smc) {
        1
    } else {
        0
    };
    expect & !0b11 | smc
}

fn conduit_of(word: u64) -> Conduit {
    if word & 1 == 1 {
        Conduit::Smc
    } else {
        Conduit::Hvc
    }
}

/// Where an entry from EL0 at its synchronous vector goes, with its
/// registers saved whole in `frame`: a trap is answered, a fault the
/// program expects goes back to it as `test_image::EXPECT` says, and
/// what goes back to EL0 is what was saved (`registers::resume`, never
/// refused) or, where the program gave an address, `registers::clean`.
#[unsafe(no_mangle)]
extern "C" fn columen_aarch64_trap(frame: &mut Frame, syndrome: u64, address: u64) {
    // SAFETY: the vector calls this with DAIF masked; the program that
    // made the entry is not running, and no other `Core` is in use.
    let mut core = unsafe { Core::take() };
    let word = core.read(Sys::Tpidr);
    if !frame.at_top(tables::stack_top()) {
        stop(
            &mut core,
            conduit_of(word),
            format_args!("an entry's frame is not at the kernel stack's top"),
        );
    }
    let conduit = conduit_of(word);
    let features = registers::Features::from_ids(core.id(Id::Pfr0), core.id(Id::Pfr1));
    let mut saved = frame.saved();
    let reg = |general: &[u64; 31], n: usize| general.get(n).copied().unwrap_or(0);
    match trap::entry(syndrome, saved.instruction, address, tables::USER_TRAP) {
        Entry::Trap => {
            let number = reg(&saved.general, 7);
            let status = match number {
                test_image::SAY => {
                    let mut bytes = [0u8; 48];
                    let words = [1, 2, 3, 4, 5, 6].map(|n| reg(&saved.general, n));
                    for (chunk, w) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
                        *chunk = w.to_le_bytes();
                    }
                    let length = usize::try_from(reg(&saved.general, 0)).unwrap_or(usize::MAX);
                    let text = bytes
                        .get(..length)
                        .and_then(|b| core::str::from_utf8(b).ok());
                    match text {
                        Some(text) => {
                            say!("columen: EL0: {text}");
                            0
                        }
                        None => 1,
                    }
                }
                test_image::EXPECT => {
                    core.write(Sys::Tpidr, kept(conduit, reg(&saved.general, 0)));
                    0
                }
                YIELD => 0,
                WAIT => {
                    say!("columen: every entry's frame was at the kernel stack's top");
                    say!("columen: the program waits, and nothing else is to run");
                    say!("columen: trap path done");
                    end(&mut core, conduit, 0)
                }
                other => stop(&mut core, conduit, format_args!("no such trap {other:#x}")),
            };
            if let Some(x7) = saved.general.get_mut(7) {
                *x7 = status;
            }
            frame.set(&registers::resume(&saved, features));
        }
        fault => {
            let (code, error, at) = match fault {
                Entry::Outside { address } => (test_image::OUTSIDE, saved.state, address),
                Entry::Fault {
                    cause,
                    error,
                    address,
                } => (cause, error, address),
                Entry::Trap => (0, 0, 0),
            };
            let expect = word & !0b11;
            if expect == 0 {
                stop(
                    &mut core,
                    conduit,
                    format_args!(
                        "the program's fault {code:#x}, error {error:#x}, at {at:#x}, which nothing expected"
                    ),
                );
            }
            say!("columen: the program's fault {code:#x} at {at:#x}, as it expected");
            core.write(Sys::Tpidr, kept(conduit, 0));
            for (n, value) in FAULT.into_iter().zip([code, error, at]) {
                if let Some(r) = saved.general.get_mut(n) {
                    *r = value;
                }
            }
            // Where it goes on is the program's word: given, so cleaned.
            saved.instruction = expect;
            match registers::clean(&saved, features) {
                Ok(clean) => frame.set(&clean),
                Err(refused) => stop(
                    &mut core,
                    conduit,
                    format_args!("the program's address to go on at refused: {refused:?}"),
                ),
            }
        }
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
