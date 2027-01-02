//! Columen's kernel image for arm64, first steps (the note on arm64 §7,
//! step 4): the core comes in at EL2 or EL1, steps down to EL1 if it
//! must, and the entry turns the MMU on and jumps to the upper half.
//! Here it reads the device tree, checks that PSCI answers from EL1 and
//! that the counter and the virtual timer work, makes the kernel's own
//! tables and a program's, writes the control registers the review made
//! rules of (A64-1) and reads each back, runs the program at EL0 and
//! answers its traps. Under `test` it ends the run through Vaahana's
//! test exit with status 0 when all held.
//!
//! The kernel proper comes in once `columen_kernel::Platform` is made of
//! `columen-arch-aarch64`'s primitives.
#![no_std]
#![no_main]

use columen_abi::{aarch64, test_image};
use columen_arch_aarch64::{Core, DeviceFrame, Direct, Frame, Frames, Id, Pl011, Sys};
use columen_hal::aarch64::control::{self, Control};
use columen_hal::aarch64::el2::{self, Conduit, Level};
use columen_hal::aarch64::registers::{self, Registers};
use columen_hal::aarch64::tables as rules;
use columen_hal::aarch64::trap::{self, Entry};
use columen_hal::aarch64::{asid, board, fdt, firmware, gic};
use columen_kernel::aarch64::boot::Processors;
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
    // A read of the page the tables hold without `AF` (C-SF-1): run
    // again twice, then told as a fault, as EXPECT has it.
    "adr x0, 3f",
    "movz x7, #{expect_low}",
    "movk x7, #{expect_high}, lsl #16",
    "blr x19",
    "cbnz x7, 9f",
    "movz x10, #{plant_low}",
    "movk x10, #{plant_high}, lsl #16",
    "ldr x11, [x10]",
    "b 9f",
    "3:",
    "cmp x4, x10",
    "b.ne 9f",
    "adr x9, 12f",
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
    "12:",
    ".byte 40",
    ".ascii \"the page without AF came back as a fault\"",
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
    plant_low = const tables::USER_PLANT & 0xffff,
    plant_high = const tables::USER_PLANT >> 16,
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

macro_rules! say {
    ($($t:tt)*) => {{
        let _ = writeln!($crate::serial(), $($t)*);
    }};
}

mod run;

/// The devices this image uses, by the board's constants (no device is
/// taken from a device tree; the board's own description comes later):
/// Vaahana's PL011 and GIC distributor; this core's redistributor is
/// found among the board's and added.
const PL011: (u64, u64) = (board::VAAHANA_PL011, rules::PAGE);
const DISTRIBUTOR: (u64, u64) = (gic::VAAHANA_DISTRIBUTOR, gic::DISTRIBUTOR_BYTES);
const _: () = assert!(
    board::VAAHANA_PL011 + rules::PAGE <= rules::DEVICES_BYTES
        && gic::VAAHANA_REDISTRIBUTORS_END <= rules::DEVICES_BYTES
);

/// Device registers at physical `at`, `bytes` of them, through
/// `DEVICES`.
fn frame(at: u64, bytes: u64) -> DeviceFrame {
    let base = usize::try_from(rules::DEVICES.wrapping_add(at)).unwrap_or(0);
    // SAFETY: the board's GIC frames lie in the first GiB, which the
    // entry's tables map at `DEVICES` as device memory, and the kernel's
    // map the distributor and this core's redistributor there too
    // (`tables::kernel` with them); one core runs, and the kernel alone
    // writes them.
    unsafe { DeviceFrame::at(base, bytes) }
}

/// This core's redistributor among the board's, by `GICR_TYPER`'s
/// affinity, and its size; none if the walk ends without it.
fn redistributor(mpidr: u64) -> Option<(u64, u64)> {
    let mut at = gic::VAAHANA_REDISTRIBUTORS;
    while at < gic::VAAHANA_REDISTRIBUTORS_END {
        let typer = frame(at, gic::REDISTRIBUTOR_BYTES).read64(gic::GICR_TYPER);
        let stride = gic::stride(typer);
        if gic::is_core(typer, mpidr) {
            return Some((at, stride));
        }
        if gic::is_last(typer) || typer == u64::MAX {
            return None;
        }
        at = at.saturating_add(stride);
    }
    None
}

/// Wait, at most `bound` counts of the counter, for `done`.
fn until(core: &Core, bound: u64, mut done: impl FnMut() -> bool) -> bool {
    let end = core.id(Id::Cntvct).saturating_add(bound);
    while core.id(Id::Cntvct) < end {
        if done() {
            return true;
        }
    }
    done()
}

/// This core's part of the GIC: its redistributor woken and its SGI
/// frame written, the timer's line and the serve interrupt enabled,
/// the CPU interface on, and its priority bits checked. `ICC_CTLR_EL1`.
fn this_core_interrupts(
    core: &mut Core,
    conduit: Conduit,
    redistributor: (u64, u64),
    bound: u64,
) -> u64 {
    let mut written = true;
    let mut control = frame(redistributor.0, redistributor.1);
    let waker = control.read(gic::GICR_WAKER) & !gic::PROCESSOR_SLEEP;
    let _ = control.write(gic::GICR_WAKER, waker);
    if !until(core, bound, || {
        control.read(gic::GICR_WAKER) & gic::CHILDREN_ASLEEP == 0
    }) {
        stop(
            core,
            conduit,
            format_args!("this core's redistributor did not wake"),
        );
    }
    let mut sgi = frame(
        redistributor.0.saturating_add(gic::SGI_FRAME),
        gic::SGI_FRAME,
    );
    for w in gic::redistributor() {
        written &= sgi.write(w.offset, w.value);
    }
    let settled = until(core, bound, || {
        control.read(gic::GICR_CTLR) & gic::GICR_RWP == 0
    });
    written &= sgi.write(gic::TIMER_ON.offset, gic::TIMER_ON.value);
    core.interrupt_interface_on();
    if !written || !settled {
        stop(
            core,
            conduit,
            format_args!("this core's redistributor was not set"),
        );
    }
    let ctlr = core.interrupt_control();
    if !gic::priorities_fit(ctlr) {
        stop(
            core,
            conduit,
            format_args!(
                "the GIC has {} priority bits, fewer than the four used",
                gic::priority_bits(ctlr)
            ),
        );
    }
    ctlr
}

/// The GIC as `columen_hal::aarch64::gic` decides, then the virtual
/// timer's interrupt taken through it once: pending at the core with
/// `DAIF` masked, acknowledged as 27, ended.
fn interrupts(core: &mut Core, conduit: Conduit, redistributor: (u64, u64), rate: u64) {
    let bound = firmware::timer_bound(rate);
    let mut distributor = frame(DISTRIBUTOR.0, DISTRIBUTOR.1);
    let _ = distributor.write(gic::GICD_CTLR, 0);
    let quiet = |d: &DeviceFrame| d.read(gic::GICD_CTLR) & gic::RWP == 0;
    if !until(core, bound, || quiet(&distributor)) {
        stop(
            core,
            conduit,
            format_args!("the GIC distributor did not settle"),
        );
    }
    let lines = gic::shared_lines(distributor.read(gic::GICD_TYPER));
    let shared = gic::FIRST_SHARED.saturating_add(lines);
    let mut written = true;
    for w in gic::distributor(gic::FIRST_SHARED, shared) {
        written &= distributor.write(w.offset, w.value);
    }
    let _ = distributor.write(gic::GICD_CTLR, gic::DISTRIBUTOR_ON);
    if !written || !until(core, bound, || quiet(&distributor)) {
        stop(
            core,
            conduit,
            format_args!("the GIC distributor was not set"),
        );
    }
    let ctlr = this_core_interrupts(core, conduit, redistributor, bound);
    // The timer, unmasked: its interrupt pends with DAIF masked.
    core.write(Sys::CntvTval, firmware::timer_ahead(rate));
    core.write(Sys::CntvCtl, 1);
    let pending = until(core, bound, || core.interrupt_pending());
    let taken = core.take_interrupt();
    core.write(Sys::CntvCtl, 0);
    if let Some(number) = taken {
        core.end(number, gic::WHOLE);
    }
    // Then with DAIF open: one interrupt, taken once by the vector
    // (`columen_aarch64_irq` counts in TPIDRRO_EL0, written 0 again
    // before EL0 runs), and none again for as long once it ended.
    core.write(Sys::Tpidrro, 0);
    core.write(Sys::CntvTval, firmware::timer_ahead(rate));
    core.write(Sys::CntvCtl, 1);
    core.open_interrupts();
    let came = until(core, bound, || core.read(Sys::Tpidrro) != 0);
    let _ = until(core, bound, || core.read(Sys::Tpidrro) > 1);
    core.close_interrupts();
    let times = core.read(Sys::Tpidrro);
    core.write(Sys::Tpidrro, 0);
    core.write(Sys::CntvCtl, 0);
    if !came || times != 1 {
        stop(
            core,
            conduit,
            format_args!("the timer's interrupt with DAIF open came {times} times"),
        );
    }
    if !pending || taken != Some(gic::VIRTUAL_TIMER) {
        stop(
            core,
            conduit,
            format_args!("the timer's interrupt: pending {pending}, taken {taken:?}"),
        );
    }
    say!(
        "columen: GICv3 on, {lines} shared lines, {} priority bits; the virtual timer's interrupt {} came through it, and once by the vector",
        gic::priority_bits(ctlr),
        gic::VIRTUAL_TIMER
    );
}

/// The probe of `gic-probe`, on the boot core with `DAIF` masked: the
/// serve interrupt sent to itself and taken with `EOImode = 1`; whether
/// it is still active after `ICC_EOIR1_EL1` and inactive after
/// `ICC_DIR_EL1`; then again, deactivated by the redistributor's
/// `GICR_ICACTIVER0` instead, and taken once more after. Memory-mapped,
/// that register is no core's own: any core that writes it writes the
/// same.
#[cfg(feature = "gic-probe")]
fn probe_gic(core: &mut Core, redistributor: (u64, u64), rate: u64) {
    const ISACTIVER0: u64 = gic::SGI_FRAME + 0x300;
    const ICACTIVER0: u64 = gic::SGI_FRAME + 0x380;
    let bound = firmware::timer_bound(rate);
    let mut frame = frame(redistributor.0, redistributor.1);
    let bit = 1u32 << gic::SERVE;
    let active = |f: &DeviceFrame| f.read(ISACTIVER0) & bit != 0;
    let Some(to_me) = gic::sgi(core.id(Id::Mpidr), gic::SERVE) else {
        say!("columen: GIC probe: no software interrupt to this core");
        return;
    };
    let before = core.interrupt_control();
    core.set_interrupt_control(before | 1 << 1);
    let mode = core.interrupt_control() >> 1 & 1;
    let take = |core: &mut Core| {
        core.sgi(to_me);
        let pending = until(core, bound, || core.interrupt_pending());
        (pending, core.take_interrupt())
    };
    let first = take(core);
    if let (_, Some(n)) = first {
        core.dropped(n);
    }
    let after_end = active(&frame);
    if let (_, Some(n)) = first {
        core.deactivate(n);
    }
    let after_dir = active(&frame);
    let second = take(core);
    if let (_, Some(n)) = second {
        core.dropped(n);
    }
    let after_end2 = active(&frame);
    let _ = frame.write(ICACTIVER0, bit);
    let after_mmio = active(&frame);
    let third = take(core);
    if let (_, Some(n)) = third {
        core.dropped(n);
        core.deactivate(n);
    }
    let last = active(&frame);
    core.set_interrupt_control(before);
    say!(
        "columen: GIC probe: EOImode read back {mode}; taken {:?}; active after EOIR {after_end}, after DIR {after_dir}",
        first
    );
    say!(
        "columen: GIC probe: taken {:?}; active after EOIR {after_end2}, after GICR_ICACTIVER0 {after_mmio}; taken again {:?}, active at the end {last}",
        second, third
    );
}

/// Where the vector for an interrupt at EL1 goes: the timer's is taken
/// as `gic::TIMER_END` orders (its condition cleared, then ended) and
/// counted; any other stops the boot, as none other is enabled.
#[unsafe(no_mangle)]
extern "C" fn columen_aarch64_irq() {
    // SAFETY: the vector calls this with interrupts masked (the
    // exception masks them) on the one core that runs; the code it
    // interrupted holds a `Core` but makes no call to it until this
    // returns, and nothing here changes what it relies on.
    let mut core = unsafe { Core::take() };
    match core.take_interrupt() {
        Some(gic::VIRTUAL_TIMER) => {
            for step in gic::TIMER_END {
                match step {
                    gic::TimerEnd::Clear => core.write(Sys::CntvCtl, 0),
                    gic::TimerEnd::End => core.end(gic::VIRTUAL_TIMER, gic::WHOLE),
                }
            }
            let count = core.read(Sys::Tpidrro).saturating_add(1);
            core.write(Sys::Tpidrro, count);
        }
        Some(other) => {
            core.end(other, gic::WHOLE);
            let conduit = conduit_of(core_word(WORD));
            stop(
                &mut core,
                conduit,
                format_args!("interrupt {other}, which nobody enabled"),
            );
        }
        None => {}
    }
}

/// The serial line of the one machine this image knows.
fn serial() -> Pl011 {
    let base = usize::try_from(rules::DEVICES + board::VAAHANA_PL011).unwrap_or(0);
    // SAFETY: Vaahana's arm64 board has its PL011 there, which the
    // entry's tables and the kernel's map at `DEVICES` plus it as device
    // memory. One core runs and each line is written whole by one call,
    // so no two writers are ever at it together.
    unsafe { Pl011::at(base) }
}

/// The physical address size `ID_AA64MMFR0_EL1.PARange` says, in bits.
const fn physical_bits(pa_range: u64) -> u32 {
    match pa_range {
        0 => 32,
        1 => 36,
        2 => 40,
        3 => 42,
        4 => 44,
        5 => 48,
        _ => 52,
    }
}

/// Where the image's entry goes once at EL1 with the MMU on, in the
/// upper half: `tree` and `tree_bytes` the device tree, physical, `image`
/// where the image is in memory.
#[unsafe(no_mangle)]
extern "C" fn columen_aarch64_main(tree: u64, entered: u64, image: u64, tree_bytes: u64) -> ! {
    // SAFETY: the entry calls this once, at EL1 with DAIF masked, on
    // the one core that runs; nothing else made a `Core`.
    let mut core = unsafe { Core::take() };
    let started = core.id(Id::Cntvct);
    if cfg!(feature = "test") {
        fault_stack_marked();
    }
    let level = el2::level(entered);
    let delta = tables::code().wrapping_sub(image);
    say!(
        "columen: arm64 kernel, entered at {}, device tree at {tree:#x}",
        match level {
            Level::One => "EL1",
            Level::Two => "EL2 and stepped down to EL1",
            Level::Other(_) => "an exception level it cannot run at",
        }
    );
    say!(
        "columen: the entry's MMU on; the image at {:#x}, {image:#x} in memory",
        tables::code()
    );
    if let Level::Other(raw) = level {
        stop(
            &mut core,
            Conduit::Hvc,
            format_args!("CurrentEL was {raw:#x}"),
        );
    }

    // The device tree, through the entry's read-only window on it.
    let bytes = usize::try_from(tree_bytes).unwrap_or(0);
    if tree == 0 || bytes == 0 {
        stop(&mut core, Conduit::Hvc, format_args!("no device tree"));
    }
    let window = usize::try_from(rules::TREE.wrapping_add(tree & 0x1f_ffff)).unwrap_or(0);
    let blob: *const u8 = core::ptr::with_exposed_provenance(window);
    // SAFETY: the entry checked the tree's magic and that it is at most
    // 2 MiB, and mapped the 2 MiB blocks it is in read-only at `TREE`;
    // nothing writes it, and it is read here alone, before the kernel's
    // tables replace the entry's.
    let blob = unsafe { core::slice::from_raw_parts(blob, bytes) };
    let read = match fdt::read(blob) {
        Ok(read) => read,
        Err(wrong) => stop(
            &mut core,
            Conduit::Hvc,
            format_args!("the device tree is refused: {wrong:?}"),
        ),
    };

    // The window was made on the firmware's word: the 2 MiB blocks it
    // shows as normal memory must be memory the tree itself names, or
    // they could lie over devices (review of c91093604, Low).
    let block = 0x20_0000u64;
    let shown = (
        tree & !(block - 1),
        tree.saturating_add(tree_bytes).saturating_add(block - 1) & !(block - 1),
    );
    let in_memory = read
        .memory
        .iter()
        .any(|(base, length)| shown.0 >= base && shown.1 <= base.saturating_add(length));
    if !in_memory {
        stop(
            &mut core,
            Conduit::Hvc,
            format_args!(
                "the device tree's window {:#x} to {:#x} is not all memory the tree names",
                shown.0, shown.1
            ),
        );
    }

    // A kernel that entered at EL2 owns it: its PSCI goes by SMC; the
    // step left nothing there that answers. Entered at EL1, the tree's
    // `/psci` says, `HVC` where it does not (review of ee86b8b4c).
    let conduit = match (level, read.smc) {
        (Level::Two, _) | (_, Some(true)) => Conduit::Smc,
        _ => Conduit::Hvc,
    };
    say!(
        "columen: device tree: {} ranges of memory, {} reserved, a seed of {} bytes, PSCI by {conduit:?}",
        read.memory.iter().count(),
        read.reserved.iter().count(),
        read.seed.1
    );
    // Kept for the vectors, in this core's state page.
    keep_core_word(WORD, kept(conduit, 0));
    core.write(Sys::Tpidrro, 0);
    if !el2::conduit_reaches(level, conduit) {
        stop(
            &mut core,
            conduit,
            format_args!("the PSCI conduit does not reach firmware from here"),
        );
    }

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

    // The processors, and each one's redistributor, found through the
    // entry's window on the first GiB, before the kernel's tables map
    // only what is used.
    let processors = match Processors::of(&read, core.id(Id::Mpidr)) {
        Ok(p) => p,
        Err(why) => stop(&mut core, conduit, format_args!("{why}")),
    };
    let Some(redistributor) = redistributor(core.id(Id::Mpidr)) else {
        stop(
            &mut core,
            conduit,
            format_args!("no GIC redistributor names this core"),
        );
    };
    let mut devices = [PL011; 2 + fdt::CPUS];
    let mut mapped = 0usize;
    for (n, (to, frame)) in devices
        .iter_mut()
        .zip(
            [Some(PL011), Some(DISTRIBUTOR)]
                .into_iter()
                .chain(processors.iter().map(crate::redistributor)),
        )
        .enumerate()
    {
        let Some(frame) = frame else {
            stop(
                &mut core,
                conduit,
                format_args!(
                    "no GIC redistributor names processor {}",
                    n.saturating_sub(2)
                ),
            );
        };
        *to = frame;
        mapped = n.saturating_add(1);
    }
    let devices = devices.get(..mapped).unwrap_or(&[]);

    // The kernel's tables and the program's, in the frames set aside.
    let bits = physical_bits(core.id(Id::Mmfr0) & 0xf);
    let ram = match rules::direct(&read.memory, &read.reserved) {
        Ok(ram) => ram,
        Err(wrong) => stop(
            &mut core,
            conduit,
            format_args!("the direct map's ranges: {wrong:?}"),
        ),
    };
    if let Some((base, length)) = ram
        .iter()
        .find(|&(base, length)| base.saturating_add(length) > 1u64 << bits)
    {
        stop(
            &mut core,
            conduit,
            format_args!("memory at {base:#x}, {length:#x} bytes, beyond {bits} bits"),
        );
    }
    let image = tables::image(delta);
    keep_core_word(DELTA, delta);
    keep_retry_record(&trap::Retry::default());
    keep_core_word(MODE, 0);
    // What the root task will be given: never the image (its stack,
    // frames and boot pages among it) or the tree, checked again here.
    let handed = match rules::handed(&ram, &image, (tree, tree_bytes), read.file) {
        Ok(handed) => handed,
        Err(wrong) => stop(
            &mut core,
            conduit,
            format_args!("the memory to hand out: {wrong:?}"),
        ),
    };
    let kept = [
        (image.physical(image.code), image.physical(image.end)),
        (tree, tree.saturating_add(tree_bytes)),
    ];
    let overlaps = handed.iter().any(|(base, length)| {
        let end = base.saturating_add(length);
        kept.iter().any(|&(from, to)| base < to && from < end)
    });
    if overlaps {
        stop(
            &mut core,
            conduit,
            format_args!("memory to hand out holds the image or the tree"),
        );
    }
    say!(
        "columen: {} MiB to hand out, the image and the tree kept out",
        handed
            .iter()
            .map(|(_, n)| n)
            .fold(0u64, u64::saturating_add)
            >> 20
    );
    let (start, end) = tables::frames();
    let (start, end) = (image.physical(start), image.physical(end));
    // SAFETY: the linker set this memory aside for the tables alone,
    // and the entry's tables map it writable at its link address,
    // `delta` above it; no Rust value lives in it.
    let mut memory = unsafe { Frames::reserved(start, end, delta) };
    let mut frames = rules::Frames::new(&mut memory, start, end);
    let kernel = rules::kernel(&mut frames, &image, ram.iter(), devices);
    let program = rules::user(&mut frames, &image, &tables::PROGRAM)
        .and_then(|root| rules::unaccessed(&mut frames, &root, tables::USER_PLANT).map(|()| root));
    let (kernel, program) = match (kernel, program) {
        (Ok(kernel), Ok(program)) => (kernel, program),
        (Err(wrong), _) | (_, Err(wrong)) => stop(
            &mut core,
            conduit,
            format_args!("the kernel's tables: {wrong}"),
        ),
    };
    let boot = u64::try_from(columen_arch_aarch64::start::boot_pages().addr()).unwrap_or(0);
    let empty = image.physical(boot).wrapping_add(7 * rules::PAGE);
    // SAFETY: nothing has loaded TTBR0_EL1 since the entry, so its
    // identity map is there; the eighth of the boot's pages is zeros,
    // never written; the kernel's tables map the image at its link
    // address as the entry's did, page by page.
    unsafe { core.load_kernel_root(&kernel, empty, delta) };
    core.load_root(&program);
    if !core.write_sctlr(control::sctlr(true)) {
        stop(
            &mut core,
            conduit,
            format_args!("SCTLR_EL1 without the MMU"),
        );
    }

    // A64-1 (b) and (c): the control registers written, then read back.
    core.write(Sys::Cntkctl, control::CNTKCTL);
    let debug = core.id(Id::Dfr0);
    let monitors = control::has_pmu(debug);
    if monitors {
        core.write(Sys::Pmuserenr, control::PMUSERENR);
    }
    core.write(Sys::Mdscr, control::MDSCR);
    core.write(Sys::Cpacr, control::CPACR);
    let control = Control {
        sctlr: core.id(Id::Sctlr),
        cntkctl: core.read(Sys::Cntkctl),
        pmuserenr: monitors.then(|| core.read(Sys::Pmuserenr)),
        mdscr: core.read(Sys::Mdscr),
        cpacr: core.read(Sys::Cpacr),
    };
    if let Some(wrong) = control::wrong(&control, control::has_trace(debug), true) {
        stop(
            &mut core,
            conduit,
            format_args!("a control register reads back wrong: {wrong:?} ({control:x?})"),
        );
    }
    say!(
        "columen: control registers as decided (SCTLR_EL1 {:#x})",
        control.sctlr
    );
    // A checking build takes the vector registers from EL1 from here on
    // (`columen_arch_aarch64::AT_REST`); the way to EL0 gives them back.
    core.write(Sys::Cpacr, columen_arch_aarch64::AT_REST);
    let asids = asids_as_decided(&mut core, conduit);
    say!(
        "columen: ASIDs of {} bits, TCR_EL1.AS {}, no CnP",
        if asids == asid::Size::Sixteen { 16 } else { 8 },
        if asids == asid::Size::Sixteen {
            "set"
        } else {
            "clear"
        }
    );
    say!(
        "columen: MMU on, the kernel's tables at {:#x} in the upper half, the program's alone in the lower at {:#x}",
        kernel.address(),
        program.address()
    );

    interrupts(&mut core, conduit, redistributor, rate);
    #[cfg(feature = "gic-probe")]
    probe_gic(&mut core, redistributor, rate);

    // The direct map walked over every range it has, and the kernel's
    // memory as `columen_hal::ram` reaches it, each `Order` kept once.
    walk(&mut core, conduit, ram);
    words(&mut core, conduit, ram, &image);

    // The firmware's random bytes, kept in `read`, are written over in
    // the tree before anything else runs (the kernel's thread's review
    // of the cut): through the direct map, as the boot's own window on
    // the tree is read-only.
    wipe_seed(&mut core, conduit, ram, tree, &read);

    // The kernel proper, over the general half of the boot.
    let mapped = core.id(Id::Cntvct);
    let (words, end) = kernel_boot(
        &mut core,
        conduit,
        &read,
        ram,
        &handed,
        (rate, [started, mapped]),
        &[
            (
                image.physical(image.code),
                image.end.wrapping_sub(image.code),
            ),
            (tree, tree_bytes),
        ],
    );
    // The lines the description gives, before any thread runs.
    run::give(&mut core, conduit);
    #[cfg(feature = "fault")]
    {
        say!("columen: TEST IMAGE: an unmapped address of the kernel's is read on purpose");
        let place: *const u64 = core::ptr::with_exposed_provenance(
            usize::try_from(rules::DEVICES.wrapping_add(0x3000_0000)).unwrap_or(0),
        );
        // SAFETY: none; the read faults on purpose (no table maps that
        // page of the device window), and the fault stops the boot.
        let _ = unsafe { place.read_volatile() };
    }
    #[cfg(feature = "overflow")]
    {
        say!("columen: TEST IMAGE: the stack is run over on purpose");
        let _ = deeper(0);
    }

    // The loader's file, when it left one, is the first cell's: built
    // and run by the kernel proper's own calls.
    let features = registers::Features::from_ids(core.id(Id::Pfr0), core.id(Id::Pfr1));
    if let Some((base, bytes)) = read.file {
        say!("columen: the loader left the first program's file at {base:#x}, {bytes} bytes");
        // The top table of a core that runs no program: the boot's page
        // of zeros, in the image, so never handed out, and never written
        // (review of babf29972, Low). Asserted, not assumed.
        let (code, image_end) = (image.physical(image.code), image.physical(image.end));
        let zeros = (0..rules::PAGE / 8).all(|n| {
            columen_hal::ram::Words::load(&words, empty.wrapping_add(n.wrapping_mul(8))) == 0
        });
        if !empty.is_multiple_of(rules::PAGE) || empty < code || empty >= image_end || !zeros {
            stop(
                &mut core,
                conduit,
                format_args!("the page of zeros at {empty:#x} is not one"),
            );
        }
        let least = columen_kernel::rest::least_ahead(rate, || {
            let from = core.id(Id::Cntvct);
            core.write(Sys::CntvCtl, 0);
            core.id(Id::Cntvct).wrapping_sub(from)
        });
        let start = run::Start {
            words,
            able: features,
            empty,
            least,
            conduit,
            processors,
        };
        let others = run::start_others(&mut core, &start, delta, rate);
        if others > 0 {
            say!("columen: {others} more cores started, each waiting for its first look");
        }
        run::begin(&mut core, &start, end);
    }
    // To EL0, by the same cleaning every thread's registers get.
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

/// `rng-seed`'s value in the tree at physical `tree` written over with
/// zeros, read back as zeros. A test image also says a fold of what
/// was there, so that two boots are seen to be given two seeds.
fn wipe_seed(core: &mut Core, conduit: Conduit, ram: fdt::Ranges, tree: u64, read: &fdt::Tree) {
    use columen_hal::ram::Words;
    // SAFETY: the kernel's tables map every page of `ram`, the tree's
    // among them (checked against `/memory` above), at `DIRECT` plus it
    // as writable normal memory; nothing else reads the tree from here.
    let mut direct = unsafe { Direct::mapped(rules::DIRECT, ram, halt) };
    let (offset, bytes) = read.seed_at;
    for (at, keep) in fdt::wipe(offset, bytes) {
        let place = tree.saturating_add(at);
        let word = direct.load(place);
        direct.store(place, word & keep);
    }
    let left = fdt::wipe(offset, bytes)
        .any(|(at, keep)| direct.load(tree.saturating_add(at)) & !keep != 0);
    if left || direct.refused() != 0 {
        stop(
            core,
            conduit,
            format_args!("the firmware's seed could not be wiped"),
        );
    }
    if cfg!(feature = "test") {
        let (seed, count) = &read.seed;
        let fold = seed
            .iter()
            .take(*count)
            .fold(0u16, |f, b| f.rotate_left(5) ^ u16::from(*b));
        say!("columen: TEST IMAGE: the firmware's seed folds to {fold:#06x}, and is wiped");
    } else {
        say!("columen: the firmware's seed wiped from the tree");
    }
}

/// Calls itself until the stack runs over (the `overflow` test image).
#[cfg(feature = "overflow")]
#[allow(unconditional_recursion)]
fn deeper(depth: u64) -> u64 {
    let mut room = [0u8; 512];
    core::hint::black_box(&mut room);
    deeper(depth.wrapping_add(1)).wrapping_add(u64::from(room[0]))
}

/// The machine as the kernel's boot sees it: physical memory through
/// the direct map, the counter, the generator where there is one.
struct Machine<'a> {
    core: &'a mut Core,
    words: Direct,
    end: u64,
    generator: bool,
}

/// The kernel's way to devices' registers: none are given yet, so every
/// read is all ones and every write is dropped.
#[derive(Debug)]
struct NoDevices;

impl columen_hal::devices::Raw for NoDevices {
    fn read16(&self, _: u64) -> u16 {
        u16::MAX
    }
    fn read32(&self, _: u64) -> u32 {
        u32::MAX
    }
    fn read64(&self, _: u64) -> u64 {
        u64::MAX
    }
    fn write16(&mut self, _: u64, _: u16) {}
    fn write32(&mut self, _: u64, _: u32) {}
    fn write64(&mut self, _: u64, _: u64) {}
}

impl columen_kernel::Platform for Machine<'_> {
    type Words = Direct;
    type Raw = NoDevices;
    fn devices(&mut self) -> NoDevices {
        NoDevices
    }
    fn without_iommu(&self) -> bool {
        true
    }
    fn interrupts_on(&self) -> bool {
        self.core.id(Id::Daif) & 1 << 7 == 0
    }
    fn words(&self) -> Direct {
        self.words.clone()
    }
    fn direct(&self) -> u64 {
        self.end
    }
    fn random(&mut self) -> Option<u64> {
        if self.generator {
            self.core.random()
        } else {
            None
        }
    }
    fn time(&self) -> u64 {
        self.core.id(Id::Cntvct)
    }
    fn counter(&mut self) -> u64 {
        self.core.id(Id::Cntvct)
    }
    fn reload_root(&mut self) {}
}

impl columen_kernel::aarch64::Platform for Machine<'_> {
    fn timer_off(&mut self) {
        self.core.write(Sys::CntvCtl, 0);
    }
}

/// The devices handed to the root task: none, but in a test image's
/// group of a device of lines alone (`line-device`, `run::LINE_DEVICE`).
fn devices() -> columen_kernel::aarch64::boot::Devices<'static> {
    #[cfg(feature = "line-device")]
    {
        use columen_abi::boot::Function;
        use columen_kernel::handed::{Handed, Of, Range, Sends};
        static ONE: Handed = Handed::one(
            Range {
                base: run::LINE_DEVICE.0,
                bits: 12,
                of: Of::Registers {
                    segment: 0,
                    number: 0,
                    bar: 0,
                },
            },
            Function {
                segment: 0,
                number: 0,
                group: Some(0),
            },
            Sends::Lines { lines: 1 },
        );
        say!(
            "columen: TEST a device of lines alone at {:#x}, its line {}",
            run::LINE_DEVICE.0,
            run::LINE_DEVICE.1
        );
        columen_kernel::aarch64::boot::Devices {
            handed: &ONE,
            groups: 1,
            vectors: 4,
        }
    }
    #[cfg(not(feature = "line-device"))]
    columen_kernel::aarch64::boot::Devices::NONE
}

/// `columen_kernel::aarch64::boot` on this machine: the kernel proper
/// and the root task's first objects in the memory handed out, the
/// GIC's frames fenced.
fn kernel_boot(
    core: &mut Core,
    conduit: Conduit,
    tree: &fdt::Tree,
    ram: fdt::Ranges,
    handed: &fdt::Ranges,
    (rate, times): (u64, [u64; 2]),
    image_kept: &[(u64, u64)],
) -> (Direct, u64) {
    use columen_core::{Owned, Phys};
    use columen_kernel::aarch64::boot::{self, Given};
    let owned = |base: u64, bytes: u64| Phys::new(base).map(|base| Owned { base, bytes });
    let (Some(distributor), Some(redistributors)) = (
        owned(gic::VAAHANA_DISTRIBUTOR, gic::DISTRIBUTOR_BYTES),
        owned(
            gic::VAAHANA_REDISTRIBUTORS,
            gic::VAAHANA_REDISTRIBUTORS_END.saturating_sub(gic::VAAHANA_REDISTRIBUTORS),
        ),
    ) else {
        stop(
            core,
            conduit,
            format_args!("the GIC's frames cannot be named"),
        );
    };
    let fenced = [distributor, redistributors];
    let generator = control::has_random(core.id(Id::Isar0));
    let mpidr = core.id(Id::Mpidr);
    let end = ram
        .iter()
        .map(|(b, n)| b.saturating_add(n))
        .max()
        .unwrap_or(0);
    // SAFETY: the kernel's tables map every page of `ram` at `DIRECT`
    // plus it as normal memory, writable but for the image's pages,
    // which the kernel is never handed (`rules::handed`).
    let words = unsafe { Direct::mapped(rules::DIRECT, ram, halt) };
    let kept = words.clone();
    let given = Given {
        tree,
        free: handed,
        mpidr,
        rate,
        generator,
        fenced: &fenced,
        times,
        kept: image_kept,
        devices: devices(),
    };
    let mut machine = Machine {
        core: &mut *core,
        words,
        end,
        generator,
    };
    // Made where entries find it, not on this stack.
    match run::keep(|| boot::boot(&mut machine, &mut serial(), &given)) {
        Ok(b) => say!(
            "columen: the kernel proper booted on arm64: {} KiB taken for its objects, {} blocks of {} MiB to the root task, {} KiB in none, {} processor",
            b.taken >> 10,
            b.blocks,
            b.handed >> 20,
            b.lost >> 10,
            b.told.processor_count
        ),
        Err(why) => stop(core, conduit, format_args!("the kernel's boot: {why:?}")),
    }
    (kept, end)
}

/// Every 2 MiB of every range of the direct map read through it, and
/// each range's last word: a range the tables left out stops here, not
/// at its first use (as on x86-64).
fn walk(core: &mut Core, conduit: Conduit, ram: fdt::Ranges) {
    use columen_hal::ram::Words;
    // SAFETY: the kernel's tables, loaded, map every page of `ram` at
    // `DIRECT` plus it as normal memory (`tables::kernel`); nothing is
    // written through this one.
    let direct = unsafe { Direct::mapped(rules::DIRECT, ram, halt) };
    let mut bytes: u64 = 0;
    for (base, length) in ram.iter() {
        let end = base.saturating_add(length);
        let mut at = base;
        while at < end {
            let _ = direct.load(at);
            at = at.saturating_add(1 << 21);
        }
        let _ = direct.load(end.saturating_sub(8));
        bytes = bytes.saturating_add(length);
    }
    if direct.refused() != 0 {
        stop(
            core,
            conduit,
            format_args!(
                "the direct map refused {} of its own words",
                direct.refused()
            ),
        );
    }
    say!(
        "columen: the direct map walked: {} ranges, {} MiB",
        ram.iter().count(),
        bytes >> 20
    );
}

/// `Direct` over the kernel's direct map: the kernel's top table read
/// through it, a word beyond the map refused, and every `Order` done
/// once, the instructions each takes run under Vaahana.
fn words(core: &mut Core, conduit: Conduit, ram: fdt::Ranges, image: &rules::Image) {
    use columen_core::{Order, Phys, Whose};
    use columen_hal::ram::Words;
    let (base, _) = tables::frames();
    let base = image.physical(base);
    // SAFETY: the kernel's tables map every page of `ram` at `DIRECT`
    // plus it as normal memory, writable but for the image's pages, and
    // nothing is written through this one.
    let mut direct = unsafe { Direct::mapped(rules::DIRECT, ram, halt) };
    let beyond = ram
        .iter()
        .map(|(b, n)| b.saturating_add(n))
        .max()
        .unwrap_or(0);
    // The top table's last entry: the image's, in the upper half.
    let root = direct.load(base.saturating_add(511 * 8));
    let missing = direct.load(beyond);
    let (Some(at), Some(user)) = (Phys::new(base), Phys::new(image.physical(image.user))) else {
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
            whose: Whose::Space(1),
        },
        Order::Cleared {
            at,
            count: 1,
            range: None,
            whose: Whose::Space(1),
        },
        Order::Code {
            at: user,
            bytes: 4096,
        },
    ] {
        direct.order(what);
    }
    // The kernel's top table has entries; the word beyond reads as none.
    if root == 0 || root == u64::MAX || missing != u64::MAX || direct.refused() != 1 {
        stop(
            core,
            conduit,
            format_args!("Direct read {root:#x} at the tables, and {missing:#x} beyond the map"),
        );
    }
    say!("columen: Words: the tables through Direct, and each Order kept");
}

/// Stop loudly from where no `Core` is at hand: what `Direct` is given.
fn halt(why: &'static str) -> ! {
    // SAFETY: called with DAIF masked by code that does not run again,
    // so no other `Core` is in use from here on.
    let mut core = unsafe { Core::take() };
    let conduit = conduit_of(core_word(WORD));
    stop(&mut core, conduit, format_args!("{why}"))
}

/// Stop loudly: say why, and end the run with a failure.
fn stop(core: &mut Core, conduit: Conduit, why: core::fmt::Arguments<'_>) -> ! {
    say!("columen: STOP: {why}");
    end(core, conduit, 1)
}

/// End the run: by the test exit in a test image, by `SYSTEM_OFF`
/// otherwise. Waits if neither returns.
fn end(core: &mut Core, conduit: Conduit, status: u64) -> ! {
    if cfg!(feature = "qemu") {
        say!("columen: test status {status}");
        let _ = core.firmware(conduit, [firmware::SYSTEM_OFF, 0, 0, 0]);
    } else if cfg!(feature = "test") {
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
    stack: u64,
) -> ! {
    // SAFETY: the vectors call this with DAIF masked; the code that was
    // interrupted never runs again, so no other `Core` is in use.
    let mut core = unsafe { Core::take() };
    let conduit = conduit_of(core_word(WORD));
    let (bottom, _) = tables::stack();
    if trap::overflowed(stack, address, bottom) {
        say!("columen: STOP: stack overflow: the stack pointer {stack:#x} ran below the stack's bottom {bottom:#x} (exception {kind} at {at:#x}, address {address:#x})");
    } else {
        say!(
            "columen: STOP: exception {kind} (ESR {syndrome:#x}, class {:#x}, at {at:#x}, address {address:#x}, x7 {number:#x}, sp {stack:#x})",
            syndrome >> 26
        );
    }
    // A test image says how deep the line took the fault stack, for the
    // smoke to hold against what columen-frames-aarch64.py measured.
    if cfg!(feature = "test") {
        say!(
            "columen: TEST IMAGE: the fault stack was used to {} bytes",
            fault_stack_used()
        );
    }
    end(&mut core, conduit, 1)
}

/// A word no stack holds by chance, written over the fault stack at
/// boot in a test image.
const MARK: u64 = 0x5afe_57ac_c0de_fa17;

/// Every word of the fault stack written with [`MARK`].
fn fault_stack_marked() {
    let (from, to) = tables::fault_stack();
    let mut at = from;
    while at < to {
        let place: *mut u64 =
            core::ptr::with_exposed_provenance_mut(usize::try_from(at).unwrap_or(0));
        // SAFETY: the fault stack, mapped writable by the entry's tables
        // and the kernel's; no fault is being told of while the boot
        // runs, so nothing else is on it.
        unsafe { place.write_volatile(MARK) };
        at = at.saturating_add(8);
    }
}

/// How many bytes of the fault stack, from its top, are no longer all
/// [`MARK`].
fn fault_stack_used() -> u64 {
    let (from, to) = tables::fault_stack();
    let mut at = from;
    while at < to {
        let place: *const u64 =
            core::ptr::with_exposed_provenance(usize::try_from(at).unwrap_or(0));
        // SAFETY: the fault stack, below this function's own frame where
        // it is not yet used; reading it changes nothing.
        if unsafe { place.read_volatile() } != MARK {
            break;
        }
        at = at.saturating_add(8);
    }
    to.saturating_sub(at)
}

/// Whether the program's tables, loaded in `TTBR0_EL1`, let it do
/// `access` at `address` now, by the rule the kernel's objects are held
/// to (`Architecture::allows`), which does not ask for `AF`.
fn program_reaches(core: &Core, address: u64, access: columen_abi::Access) -> bool {
    use columen_core::Architecture;
    let (start, end) = tables::frames();
    let image = tables::image(core_word(DELTA));
    let (start, end) = (image.physical(start), image.physical(end));
    // SAFETY: the tables' memory the linker set aside, mapped writable
    // at its link address `image.delta` above it; only read here, with
    // DAIF masked on the one core.
    let memory = unsafe { Frames::reserved(start, end, image.delta) };
    let root = core.id(Id::Ttbr0) & 0x0000_ffff_ffff_f000;
    rules::entry_at(&memory, root, address)
        .is_some_and(|entry| columen_core::Aarch64::allows(entry, access))
}

/// The words of this core's state page (`tables::core_state`): the
/// record of the fault it last ran again, then the image's delta, and
/// those below. `run`'s `Held` is in the same page, after them.
const RETRY: u64 = 0;
const DELTA: u64 = 4;
/// Which program entries are for: the image's own (0), or the kernel
/// proper's first cell ([`MODE_KERNEL`], `run`).
const MODE: u64 = 5;
const MODE_KERNEL: u64 = 1;
/// The conduit and what the image's own program expects ([`kept`]).
const WORD: u64 = 6;
/// This core's number in the kernel's numbering.
const CORE: u64 = 7;
/// The ASIDs as the entry left them, read back: `TCR_EL1.AS` as
/// `ASIDBits` says, `A1` clear, no `CnP` (A64-13's Lows). A test image
/// built `narrow-asid` reads `AS` as clear, and must stop here where
/// the processor has sixteen bits.
fn asids_as_decided(core: &mut Core, conduit: Conduit) -> asid::Size {
    let mmfr0 = core.id(Id::Mmfr0);
    let tcr = core.id(Id::Tcr);
    let tcr = if cfg!(feature = "narrow-asid") {
        tcr & !asid::TCR_AS
    } else {
        tcr
    };
    let ttbr = [core.id(Id::Ttbr0), core.id(Id::Ttbr1)];
    if let Some(wrong) = asid::wrong(mmfr0, tcr, ttbr) {
        stop(
            core,
            conduit,
            format_args!("the ASIDs: {wrong} (ID_AA64MMFR0_EL1 {mmfr0:#x}, TCR_EL1 {tcr:#x})"),
        );
    }
    // The order a space that shares a number is loaded in, as the
    // loads will run it: a plant (`forget-first`) forgets first.
    let (empty, table) = (0x1000, 0x2000);
    let steps = asid::load(table, asid::SHARED, empty, asid::Size::of(mmfr0));
    if !asid::keeps_apart(&steps, empty) {
        stop(
            core,
            conduit,
            format_args!("the ASIDs: a shared number is forgotten with another root in"),
        );
    }
    // What an unmap forgets, and how, as the table writer will run it
    // (review of 817188c87): under HVF the host broadcasts every TLBI,
    // so no program can see a core's alone; this is the check. The
    // plant `table-by-page` is told and goes on, for the second
    // thread's window that would see it on a host that does not; so is
    // any plant in an image built `tell-check`, for a run of the
    // windows with `local-forget` or `nsh` on a KVM host or a board.
    if let Err(wrong) = columen_hal::aarch64::order::wrong() {
        if cfg!(feature = "tell-check") {
            say!("columen: the boot's check would stop the boot: {wrong}");
        } else if cfg!(feature = "table-by-page") {
            say!("columen: the plant table-by-page would stop the boot: {wrong}");
        } else {
            stop(
                core,
                conduit,
                format_args!("what an unmap forgets: {wrong}"),
            );
        }
    }
    asid::Size::of(mmfr0)
}

/// Set by a core started by PSCI: [`IN_STEP`] once the kernel has it,
/// [`OUT_OF_STEP`] if its counter is not in step with the boot core's.
const ARRIVED: u64 = 8;
const IN_STEP: u64 = 1;
const OUT_OF_STEP: u64 = 2;
/// The exchange of counters (`columen_kernel::others::Apart`): the
/// started core counts `ASKS` up, the boot core writes its own count
/// into `THEIRS` and then the same number into `ANSWERS`. What the
/// started core found, where it is out of step, in `STEP`.
const ASKS: u64 = 9;
const ANSWERS: u64 = 10;
const THEIRS: u64 = 11;
const STEP: u64 = 12;
/// A `no-forget` plant's: set once this core has loaded a program's
/// tables.
#[cfg(feature = "no-forget")]
const PLANT: u64 = 13;

/// Word `n` of this core's state page.
fn core_word(n: u64) -> u64 {
    let place: *const u64 = core::ptr::with_exposed_provenance(
        usize::try_from(tables::core_state().wrapping_add(n.wrapping_mul(8))).unwrap_or(0),
    );
    // SAFETY: this core's state page, mapped writable by the entry's
    // tables and the kernel's; read and written only by this core with
    // DAIF masked, through these two functions.
    unsafe { place.read_volatile() }
}

/// Word `n` of the state page at `state`, as two cores share it: the
/// exchange of counters and `ARRIVED`. Only with the MMU and caches on,
/// on both cores: exclusives on memory that is not cacheable need not
/// work.
fn shared_word(state: u64, n: u64) -> &'static core::sync::atomic::AtomicU64 {
    let place: *mut u64 = core::ptr::with_exposed_provenance_mut(
        usize::try_from(state.wrapping_add(n.wrapping_mul(8))).unwrap_or(0),
    );
    // SAFETY: a core's state page, mapped writable by the kernel's
    // tables, 8-aligned; these words are used only through atomics once
    // both cores run, never through `core_word` or `keep_word_of`.
    unsafe { core::sync::atomic::AtomicU64::from_ptr(place) }
}

/// Write word `n` of another core's state page, before it starts.
fn keep_word_of(state: u64, n: u64, word: u64) {
    let place: *mut u64 = core::ptr::with_exposed_provenance_mut(
        usize::try_from(state.wrapping_add(n.wrapping_mul(8))).unwrap_or(0),
    );
    // SAFETY: as for `word_of`; the core it is for does not run yet.
    unsafe { place.write_volatile(word) };
}

/// Write word `n` of it.
fn keep_core_word(n: u64, word: u64) {
    let place: *mut u64 = core::ptr::with_exposed_provenance_mut(
        usize::try_from(tables::core_state().wrapping_add(n.wrapping_mul(8))).unwrap_or(0),
    );
    // SAFETY: as for `core_word`.
    unsafe { place.write_volatile(word) };
}

/// This core's record of the fault it last ran again.
fn retry_record() -> trap::Retry {
    trap::Retry {
        thread: core_word(RETRY),
        at: core_word(RETRY + 1),
        address: core_word(RETRY + 2),
        count: core_word(RETRY + 3),
    }
}

/// Keep it.
fn keep_retry_record(record: &trap::Retry) {
    keep_core_word(RETRY, record.thread);
    keep_core_word(RETRY + 1, record.at);
    keep_core_word(RETRY + 2, record.address);
    keep_core_word(RETRY + 3, record.count);
}

/// What the kernel keeps in its core word [`WORD`], which EL0 cannot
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
    // The plant `kernel-vector`: a vector instruction of the kernel's,
    // `FMOV D0, XZR`, at a program's call; the checking build must stop.
    #[cfg(feature = "kernel-vector")]
    // SAFETY: a plant's: it changes `d0` alone, if it runs at all.
    unsafe {
        core::arch::asm!(".inst 0x9e6703e0", options(nomem, nostack, preserves_flags));
    }
    let word = core_word(WORD);
    if !frame.at_top(tables::call_top()) {
        stop(
            &mut core,
            conduit_of(word),
            format_args!("an entry's frame is not at the kernel stack's top"),
        );
    }
    let conduit = conduit_of(word);
    if core_word(MODE) == MODE_KERNEL {
        run::entered(&mut core, frame, syndrome, address);
        return;
    }
    if syndrome == columen_arch_aarch64::INTERRUPTED {
        stop(
            &mut core,
            conduit,
            format_args!("an interrupt from EL0, which the image's own program never has"),
        );
    }
    let features = registers::Features::from_ids(core.id(Id::Pfr0), core.id(Id::Pfr1));
    let mut saved = frame.saved();
    let reg = |general: &[u64; 31], n: usize| general.get(n).copied().unwrap_or(0);
    match trap::entry(syndrome, saved.instruction, address, tables::USER_TRAP) {
        Entry::Trap => {
            keep_retry_record(&trap::Retry::default());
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
                    keep_core_word(WORD, kept(conduit, reg(&saved.general, 0)));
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
            // A fault the tables may already answer (A64-9), run again
            // at most twice in a row (C-SF-1).
            if trap::may_be_stale(syndrome) {
                let reaches = program_reaches(&core, address, trap::access(syndrome));
                let mut record = retry_record();
                let verdict = record.judge(0, saved.instruction, address, reaches);
                keep_retry_record(&record);
                match verdict {
                    trap::Again::Run => {
                        frame.set(&registers::resume(&saved, features));
                        return;
                    }
                    trap::Again::Disagree => say!(
                        "columen: the tables say yes and the processor no, {} times in a row at {:#x}, address {address:#x}",
                        trap::MOST_IN_A_ROW,
                        saved.instruction
                    ),
                    trap::Again::Report => {}
                }
            } else {
                keep_retry_record(&trap::Retry::default());
            }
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
            keep_core_word(WORD, kept(conduit, 0));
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

/// Where a core started by PSCI comes from its entry
/// (`columen_secondary_start`), on its own stacks with the MMU on, at
/// the level `entered` says it came in at: its control registers as the
/// boot core's, its part of the GIC, its timer off, then the kernel's
/// (`run::arrives`).
#[unsafe(no_mangle)]
extern "C" fn columen_aarch64_secondary(state: u64, entered: u64) -> ! {
    // SAFETY: the entry calls this once on this core, at EL1 with DAIF
    // masked; nothing else made a `Core` here.
    let mut core = unsafe { Core::take() };
    let conduit = conduit_of(core_word(WORD));
    let n = core_word(CORE);
    if state != tables::core_state() || matches!(el2::level(entered), Level::Other(_)) {
        stop(&mut core, conduit, format_args!("core {n} came in wrong"));
    }
    if !core.write_sctlr(control::sctlr(true)) {
        stop(
            &mut core,
            conduit,
            format_args!("core {n}: SCTLR_EL1 without the MMU"),
        );
    }
    core.write(Sys::Cntkctl, control::CNTKCTL);
    let debug = core.id(Id::Dfr0);
    let monitors = control::has_pmu(debug);
    if monitors {
        core.write(Sys::Pmuserenr, control::PMUSERENR);
    }
    core.write(Sys::Mdscr, control::MDSCR);
    core.write(Sys::Cpacr, control::CPACR);
    core.write(Sys::Tpidrro, 0);
    let control = Control {
        sctlr: core.id(Id::Sctlr),
        cntkctl: core.read(Sys::Cntkctl),
        pmuserenr: monitors.then(|| core.read(Sys::Pmuserenr)),
        mdscr: core.read(Sys::Mdscr),
        cpacr: core.read(Sys::Cpacr),
    };
    if let Some(wrong) = control::wrong(&control, control::has_trace(debug), true) {
        stop(
            &mut core,
            conduit,
            format_args!("core {n}: a control register reads back wrong: {wrong:?}"),
        );
    }
    core.write(Sys::Cpacr, columen_arch_aarch64::AT_REST);
    let _ = asids_as_decided(&mut core, conduit);
    core.write(Sys::CntvCtl, 0);
    let Some(redistributor) = redistributor(core.id(Id::Mpidr)) else {
        stop(
            &mut core,
            conduit,
            format_args!("core {n}: no GIC redistributor names it"),
        );
    };
    let bound = firmware::timer_bound(core.id(Id::Cntfrq));
    let _ = this_core_interrupts(&mut core, conduit, redistributor, bound);
    run::arrives(&mut core)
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
