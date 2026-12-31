//! What the kernel does with an exception, an interrupt or a call,
//! decided in safe code over the words the entry code saved
//! (hardware layer design §5b, H3-3 and H3-4).
//!
//! An entry from the kernel itself stops the machine with the
//! registers on the serial port: a kernel that faulted has no state
//! to trust. Two do not.
//!
//! A single step at the first instruction of the entry of `SYSCALL`
//! (review finding C-H3-1): a program can set the trap flag and make
//! a call, and the processor then reports the step there, in the
//! kernel, before one instruction of the kernel ran. The kernel
//! never uses the debug registers and never sets the trap flag, so
//! a debug exception in kernel mode is that one or a bug: it is
//! gone on from only when it reports a step and nothing else, its
//! address is that instruction's, the mask register read back is
//! what the boot wrote, and the trap flag is clear in the flags it
//! saved (the processor cleared it on the way in, as the mask
//! register says; nothing is changed, and the entry goes on).
//! Measured on a Zen 5 processor: with the flag in the mask no step
//! is reported there at all, and with the flag left out of the mask
//! one is, with the flag still set. That one stops.
//!
//! A general protection fault at the one instruction that loads a
//! thread's floating-point and vector registers, when the processor
//! refuses the saved area. The entry sends the processor on at the
//! address where that load reports "refused"; what happens to the
//! thread is the hardware layer's to say
//! (`columen_hal::x86_64::Machine`). There is one such address,
//! given by the architecture crate, and no table of them.
//!
//! An interrupt taken where a core waits for one
//! (`columen_arch_x86_64::start`): the one address in the kernel
//! where interrupts are on. It is the interrupt another core sends
//! to have its records looked at, or the one the controller raises
//! for an interrupt that went away; the first is said to have been
//! handled, and both return. Any other vector there, and either
//! anywhere else in the kernel, stops.
//!
//! An entry from a program is not decided here but named
//! ([`Entry`]): the caller has the thread it belongs to.

use columen_hal::uart::Log;
use columen_hal::x86_64::apic;
use columen_hal::x86_64::descriptors::{debug, flag, vector, Frame, KERNEL_CODE, USER_CODE};
use columen_hal::x86_64::legacy;
use columen_hal::x86_64::syscall;
use columen_hal::x86_64::{outside_vector, SERVE_VECTOR, TIMER_VECTOR};

/// What the processor's own registers said when the entry was made.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Told {
    /// The debug status register (DR6).
    pub debug: u64,
    /// The address a page fault was about (CR2).
    pub address: u64,
}

/// The addresses of the kernel's own code that an entry is compared
/// with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Places {
    /// The instruction that loads extended registers: the one whose
    /// fault the kernel goes on from.
    pub restore: u64,
    /// Where that load reports that the processor refused.
    pub refused: u64,
    /// The read and the write of a register the processor may
    /// refuse, each with where it reports that: the two other
    /// instructions whose fault the kernel goes on from.
    pub registers: [(u64, u64); 2],
    /// The first instruction of the entry of `SYSCALL`.
    pub call: u64,
    /// The first instruction of the entry of `SYSCALL` from 32-bit
    /// code.
    pub call_32: u64,
    /// The instruction after the one a core halts at while it
    /// waits for an interrupt.
    pub idle: u64,
}

/// The vector of the invalid opcode exception.
const INVALID_OPCODE: u64 = 6;
/// The vector of the general protection fault.
const GENERAL_PROTECTION: u64 = 13;

/// An entry from a program.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Entry {
    /// `SYSCALL`. Whether it is a call is for `Kernel::judge_trap`
    /// to say, from where it was made.
    Call,
    /// Something the program did that the processor refused, or its
    /// own single step: its fault to hear of. The address is what a
    /// page fault was about.
    Fault {
        /// The exception.
        vector: u64,
        /// The processor's error code.
        error: u64,
        /// The address of a page fault, else zero.
        address: u64,
    },
    /// An interrupt from outside that arrived while the program ran.
    Interrupt(u8),
}

/// What the entry code does next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trapped {
    /// Restore the saved words and go on.
    Return,
    /// Another core asked this one, which was waiting, to look at
    /// its records: tell the controller the interrupt was handled,
    /// restore the saved words and go on.
    Asked,
    /// Go no further: the machine stops. The registers were written
    /// to the log.
    Stop,
    /// Go no further and say nothing: another core stops the
    /// machine and says why, or this one already does.
    Halt,
    /// The entry is from a program, and the caller's to handle: it
    /// goes on by restoring the saved words, or with [`stop`].
    User(Entry),
}

/// The name of an exception.
#[must_use]
pub const fn name(vector: u64) -> &'static str {
    match vector {
        0 => "divide error",
        1 => "debug",
        2 => "non-maskable interrupt",
        3 => "breakpoint",
        4 => "overflow",
        5 => "bound range",
        6 => "invalid opcode",
        7 => "device not available",
        8 => "double fault",
        10 => "invalid task segment",
        11 => "segment not present",
        12 => "stack fault",
        13 => "general protection",
        14 => "page fault",
        16 => "x87 floating point",
        17 => "alignment check",
        18 => "machine check",
        19 => "SIMD floating point",
        20 => "virtualization",
        21 => "control protection",
        29 => "VMM communication",
        30 => "security",
        32..=255 => "interrupt",
        syscall::CALL => "call",
        syscall::CALL_32 => "32-bit call",
        _ => "reserved",
    }
}

/// Decide an entry. `mask` reads the register of the flags cleared
/// at `SYSCALL`; it is asked only when a step at a call entry is
/// about to be gone on from. `core` is what
/// `columen_hal::x86_64::paging::core_at` makes of the address the entry
/// code passed. `loud` is for smoke and test images, which say
/// when an entry returns; the kernel proper writes nothing on that
/// path (review finding C-H3-4).
///
/// `stopping` is whether a core has claimed the machine's stop
/// (`columen_hal::x86_64::stopping`): the interrupt nothing holds back is
/// then that core's word, and this one halts with nothing said.
/// `claim` claims the stop for this core, and is asked before
/// anything is written about one: where it is not had, nothing is
/// written.
#[allow(clippy::too_many_arguments)]
pub fn trap(
    frame: &mut Frame,
    told: Told,
    places: Places,
    mask: impl FnOnce() -> u64,
    core: Option<u64>,
    log: &mut impl Log,
    loud: bool,
    stopping: bool,
    claim: impl FnOnce() -> bool,
) -> Trapped {
    if stopping && frame.vector == u64::from(vector::NMI) {
        return Trapped::Halt;
    }
    let stop = |frame: &Frame, log: &mut _, why: &str| {
        if claim() {
            stop(frame, told, log, why);
            Trapped::Stop
        } else {
            Trapped::Halt
        }
    };
    // A register the processor refused, at one of the two
    // instructions that ask for one it may refuse: the kernel goes
    // on where the access says so. Nothing of the core's state is
    // looked at for it, so the boot core may ask before it is on a
    // stack of its own.
    if frame.cs == u64::from(KERNEL_CODE) && frame.vector == GENERAL_PROTECTION {
        if let Some((_, refused)) = places.registers.iter().find(|(at, _)| *at == frame.rip) {
            frame.rip = *refused;
            return Trapped::Return;
        }
    }
    // The entry code found the core from the stack it runs on. A
    // stack that is no core's is no state to go on from, whoever
    // made the entry.
    if core.is_none() {
        return stop(frame, log, "an entry on a stack that is no core's");
    }
    if frame.cs == u64::from(USER_CODE) {
        return match frame.vector {
            syscall::CALL => Trapped::User(Entry::Call),
            // No program can be in 32-bit code, so this entry is not
            // reached; if it is, it is refused like an instruction
            // that is none.
            syscall::CALL_32 => Trapped::User(Entry::Fault {
                vector: INVALID_OPCODE,
                error: 0,
                address: 0,
            }),
            v if v == u64::from(vector::NMI) || v == u64::from(vector::MACHINE_CHECK) => {
                stop(frame, log, "the machine itself, while a program ran")
            }
            v @ 0..32 => Trapped::User(Entry::Fault {
                vector: v,
                error: frame.error,
                address: if v == u64::from(vector::PAGE_FAULT) {
                    told.address
                } else {
                    0
                },
            }),
            v => match u8::try_from(v) {
                Ok(v) => Trapped::User(Entry::Interrupt(v)),
                Err(_) => stop(frame, log, "an entry the kernel does not have"),
            },
        };
    }
    // Any other code segment is the kernel's own: the segment table
    // has four, and a program can load neither of the kernel's.
    let from_kernel = frame.cs == u64::from(KERNEL_CODE);
    let step_only = told.debug & debug::STEP != 0
        && told.debug & (debug::BREAKPOINTS | debug::GUARDED | debug::TASK) == 0;
    let at_a_call = frame.rip == places.call || frame.rip == places.call_32;
    // The flags of such a step are the kernel's, after the processor
    // cleared what the mask register names: with the trap flag still
    // set there, the register is not what the boot wrote, and the
    // kernel would be stepped through. That stops.
    let masked = frame.rflags & flag::TRAP == 0;
    // The register itself is asked first, and last of all: only an
    // entry that would be gone on from pays for the read. What it
    // holds is compared whole, so a flag the saved words cannot show
    // missing (the direction flag, the interrupt flag of a program
    // that never had it) stops as well.
    if from_kernel
        && frame.vector == u64::from(vector::DEBUG)
        && step_only
        && at_a_call
        && mask() == syscall::FMASK_VALUE
        && masked
    {
        if loud {
            log.text(
                "columen: TEST single step at the first instruction of the call entry: going on\n",
            );
        }
        return Trapped::Return;
    }
    if from_kernel && frame.vector == GENERAL_PROTECTION && frame.rip == places.restore {
        frame.rip = places.refused;
        if loud {
            log.text("columen: TEST the processor refused a saved state: going on without it\n");
        }
        return Trapped::Return;
    }
    // Interrupts are on at one place in the kernel, so one that was
    // taken anywhere else, or with them off in what was saved, was
    // not taken where the kernel waits.
    let waiting = from_kernel && frame.rip == places.idle && frame.rflags & flag::INTERRUPTS != 0;
    if waiting && frame.vector == u64::from(SERVE_VECTOR) {
        return Trapped::Asked;
    }
    if waiting && frame.vector == u64::from(apic::SPURIOUS_VECTOR) {
        return Trapped::Return;
    }
    // A device's interrupt, at a vector for handlers, or the IOMMUs' own: the core goes
    // back to where it waited, which goes on to take the kernel's
    // lock and asks the interrupt controller what is in service
    // (`columen_hal::x86_64::Machine::in_service`). The controller is
    // not told here that the interrupt was handled: it is not, yet.
    if waiting && outside_vector(frame.vector).is_some() {
        return Trapped::Return;
    }
    // The core's timer, likewise: where it waited the core asks the
    // controller whether the timer fired
    // (`columen_hal::x86_64::Machine::timer_fired`).
    if waiting && frame.vector == u64::from(TIMER_VECTOR) {
        return Trapped::Return;
    }
    // The old interrupt controllers are masked, and can still raise
    // the one interrupt of each that says a line went away.
    if waiting && u8::try_from(frame.vector).is_ok_and(legacy::spurious) {
        return Trapped::Return;
    }
    if from_kernel && frame.vector >= 32 && frame.vector < 256 {
        return stop(frame, log, "an interrupt the kernel did not ask for");
    }
    stop(frame, log, "kernel fault")
}

/// Write what was saved to the log, under the reason the machine
/// stops for.
pub fn stop(frame: &Frame, told: Told, log: &mut impl Log, why: &str) {
    let f = *frame;
    log.text("columen: STOP ");
    log.text(why);
    log.text(": vector ");
    log.decimal(f.vector);
    log.text(" (");
    log.text(name(f.vector));
    log.text("), error ");
    log.hex(f.error);
    log.text(", at ");
    log.hex(f.rip);
    log.text("\n");
    let mut line = |words: &[(&str, u64)]| {
        log.text("columen:  ");
        for (name, value) in words {
            log.text(" ");
            log.text(name);
            log.text(" ");
            log.hex(*value);
        }
        log.text("\n");
    };
    line(&[
        ("cs", f.cs),
        ("ss", f.ss),
        ("rflags", f.rflags),
        ("rsp", f.rsp),
        ("address", told.address),
        ("debug", told.debug),
    ]);
    line(&[
        ("rax", f.rax),
        ("rbx", f.rbx),
        ("rcx", f.rcx),
        ("rdx", f.rdx),
        ("rsi", f.rsi),
        ("rdi", f.rdi),
        ("rbp", f.rbp),
    ]);
    line(&[
        ("r8", f.r8),
        ("r9", f.r9),
        ("r10", f.r10),
        ("r11", f.r11),
        ("r12", f.r12),
        ("r13", f.r13),
        ("r14", f.r14),
        ("r15", f.r15),
    ]);
}
