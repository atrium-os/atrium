//! x86-64 (`columen_abi::x86_64`, kernel spec §5.2).

use crate::buffer::{self, Buffer};
use crate::clock::{self, Clock};
use crate::{Gate, Registers};
use core::arch::asm;
use core::sync::atomic::AtomicU64;

/// A cell's page of trap stubs: the only place its traps are made
/// from. It begins with the trap instruction and a return.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TrapPage {
    address: u64,
}

impl TrapPage {
    /// The trap page mapped at `address`.
    ///
    /// # Safety
    /// `address` is where the kernel, or whoever built this cell,
    /// mapped the cell's registered trap page to be run, and it stays
    /// mapped while the value is used. The page holds the trap
    /// instruction followed by a return at its first byte.
    #[must_use]
    pub const unsafe fn at(address: u64) -> TrapPage {
        TrapPage { address }
    }
}

impl Gate for TrapPage {
    fn enter(&self, r: &mut Registers) {
        let [a, b, c, d, e, f] = &mut r.words;
        // SAFETY: by `TrapPage::at` the address holds the trap
        // instruction and a return, so control comes back here with
        // the stack as it was but for the return address the call
        // pushed and the stub took off. Every register the kernel may
        // write is named, and the two the processor overwrites are
        // given up. The block takes no option: the kernel may write
        // the thread's message buffer and its rate page during the
        // trap, so memory is not promised unchanged (`nomem`,
        // `readonly`), the call uses the stack (`nostack`), and the
        // flags are the processor's afterwards (`preserves_flags`).
        unsafe {
            asm!(
                "call rcx",
                inout("rcx") self.address => _,
                inout("rax") r.trap,
                inout("rdi") r.capability,
                inout("rsi") r.info,
                inout("rdx") r.second,
                inout("r10") r.timeout,
                inout("r8") *a, inout("r9") *b, inout("r12") *c,
                inout("r13") *d, inout("r14") *e, inout("r15") *f,
                out("r11") _,
            );
        }
    }
}

/// The processor's count of time, read in its place among the
/// instructions around it (`LFENCE` before and after, as the kernel
/// reads it): a reading set beside a deadline says the moment the
/// code says.
#[must_use]
pub fn counter() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: RDTSC reads a counter into two registers and touches
    // nothing else, and LFENCE changes nothing; the kernel leaves the
    // counter readable by programs.
    unsafe {
        asm!("lfence", "rdtsc", "lfence", out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags));
    }
    (u64::from(high) << 32) | u64::from(low)
}

/// The cell cannot go on: an instruction that is none, which is the
/// thread's fault for whoever handles its faults.
pub fn stop() -> ! {
    loop {
        // SAFETY: UD2 is defined to raise the invalid opcode
        // exception and do nothing else.
        unsafe { asm!("ud2", options(nomem, nostack)) };
    }
}

/// The message buffer mapped at `address`.
///
/// # Safety
/// `address` is a multiple of 8 at which one frame of 4 KiB is mapped
/// to be read and written **for the rest of the program**, and that
/// frame is the buffer of the thread that uses the value and of no
/// other thread. A cell that moves or unmaps its buffer must not have
/// made this value for it: the lifetime is the program's.
#[must_use]
pub unsafe fn buffer_at(address: usize) -> Buffer<'static> {
    // SAFETY: by the function's contract 512 words are mapped there,
    // aligned, for good; they are shared with the kernel, which
    // writes them at any moment, and atomic words are what such
    // memory may be read and written as.
    Buffer::over(unsafe {
        &*core::ptr::with_exposed_provenance::<[AtomicU64; buffer::WORDS]>(address)
    })
}

/// The rate page mapped at `address`.
///
/// # Safety
/// `address` is a multiple of 8 at which the kernel's rate page is
/// mapped to be read for the rest of the program.
#[must_use]
pub unsafe fn clock_at(address: usize) -> Clock<'static> {
    // SAFETY: by the function's contract the page's first words are
    // mapped there, aligned, for good; the kernel may write them at
    // any moment, and they are only ever loaded here.
    Clock::over(unsafe {
        &*core::ptr::with_exposed_provenance::<[AtomicU64; clock::WORDS]>(address)
    })
}

/// Words that nobody writes, mapped at `address`: the boot
/// information, or a cell's start record.
///
/// # Safety
/// `address` is a multiple of 8 at which `count` words are mapped to
/// be read for the rest of the program, in frames that are sealed or
/// that nothing has mapped for writing: a start record's frame is
/// one its loader has already unmapped from itself.
#[must_use]
pub unsafe fn words_at(address: usize, count: usize) -> &'static [u64] {
    // SAFETY: by the function's contract.
    unsafe {
        core::slice::from_raw_parts(core::ptr::with_exposed_provenance::<u64>(address), count)
    }
}
