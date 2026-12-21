//! What the kernel does with an exception or interrupt, decided in
//! safe code over the words the entry code saved (hardware layer
//! design §5b, H3-3).
//!
//! As of step H3 (a) there is no user mode, so every entry is from
//! the kernel itself, and all but one stop the machine with the
//! registers on the serial port: a kernel that faulted has no state
//! to trust. The one that returns is a single step that the kernel
//! did not ask for (review finding C-H3-1): a user can set the trap
//! flag and make a system call, and the processor then reports the
//! step at the first instruction of the kernel's entry. The kernel
//! never uses the debug registers, so a debug exception in kernel
//! mode that reports a step and nothing else is that one; its flag
//! is cleared and the kernel goes on. `INT1` reports no step, and
//! stops like any other fault.
//!
//! One fault of the kernel's own is gone on from: a general
//! protection fault at the one instruction that loads a thread's
//! floating-point and vector registers, when the processor refuses
//! the saved area. The entry sends the processor on at the address
//! where that load reports "refused"; what happens to the thread is
//! the hardware layer's to say (`columen_hal::x86_64::Machine`).
//! There is one such address, given by the architecture crate, and
//! no table of them.

use columen_hal::descriptors::{debug, flag, vector, Frame};
use core::fmt::Write;

/// What the processor's own registers said when the entry was made.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Told {
    /// The debug status register (DR6).
    pub debug: u64,
    /// The address a page fault was about (CR2).
    pub address: u64,
}

/// The one instruction whose fault the kernel goes on from, and
/// where it goes on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Recover {
    /// The address of the instruction that loads extended registers.
    pub at: u64,
    /// Where the load reports that the processor refused.
    pub to: u64,
}

/// The vector of the general protection fault.
const GENERAL_PROTECTION: u64 = 13;

/// What the entry code does next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trapped {
    /// Restore the saved words and go on.
    Return,
    /// Go no further: the machine stops.
    Stop,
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
        _ => "reserved",
    }
}

/// Decide an entry. `loud` is for smoke and test images, which say
/// when an entry returns; the kernel proper writes nothing on that
/// path (review finding C-H3-4).
pub fn trap(
    frame: &mut Frame,
    told: Told,
    recover: Recover,
    log: &mut impl Write,
    loud: bool,
) -> Trapped {
    macro_rules! say {
        ($($arg:tt)*) => { let _ = writeln!(log, $($arg)*); };
    }
    let from_kernel = frame.cs & 3 == 0;
    let step_only = told.debug & debug::STEP != 0
        && told.debug & (debug::BREAKPOINTS | debug::GUARDED | debug::TASK) == 0;
    if from_kernel && frame.vector == u64::from(vector::DEBUG) && step_only {
        frame.rflags &= !flag::TRAP;
        if loud {
            say!(
                "columen: TEST single step in kernel mode at {:#x}: trap flag cleared, going on",
                frame.rip
            );
        }
        return Trapped::Return;
    }
    if from_kernel && frame.vector == GENERAL_PROTECTION && frame.rip == recover.at {
        frame.rip = recover.to;
        if loud {
            say!("columen: TEST the processor refused a saved state: going on without it");
        }
        return Trapped::Return;
    }
    let f = *frame;
    say!(
        "columen: STOP {}: vector {} ({}), error {:#x}, at {:#x}",
        if from_kernel {
            "kernel fault"
        } else {
            "entry from user mode before there is any"
        },
        f.vector,
        name(f.vector),
        f.error,
        f.rip
    );
    say!(
        "columen:   cs {:#x} ss {:#x} rflags {:#x} rsp {:#x} address {:#x} debug {:#x}",
        f.cs,
        f.ss,
        f.rflags,
        f.rsp,
        told.address,
        told.debug
    );
    say!(
        "columen:   rax {:#x} rbx {:#x} rcx {:#x} rdx {:#x} rsi {:#x} rdi {:#x} rbp {:#x}",
        f.rax,
        f.rbx,
        f.rcx,
        f.rdx,
        f.rsi,
        f.rdi,
        f.rbp
    );
    say!(
        "columen:   r8 {:#x} r9 {:#x} r10 {:#x} r11 {:#x} r12 {:#x} r13 {:#x} r14 {:#x} r15 {:#x}",
        f.r8,
        f.r9,
        f.r10,
        f.r11,
        f.r12,
        f.r13,
        f.r14,
        f.r15
    );
    Trapped::Stop
}
