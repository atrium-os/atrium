//! The code another processor begins in when it is started, and
//! where a core waits with interrupts on (hardware layer design §5c,
//! H4-4 and H4-6).
//!
//! A started processor has 16 bits, no stack and no tables. The code
//! is copied to the first byte of a page below 1 MiB and reads every
//! address it needs from words at the end of that page, which
//! `columen_hal::x86_64::start` lays out and the starting core writes: the
//! code itself holds none, and is never run where it is linked. It
//! goes to 32 bits, loads the top table made for it
//! (`columen_hal::x86_64::paging::start_table`), goes to 64 bits, takes its
//! stack and jumps into the kernel with one argument.
//!
//! Only the kernel's image has this code.

use crate::{Core, Direct};
use columen_hal::x86_64::paging::{DIRECT, MOST_DIRECT};
use columen_hal::x86_64::start::{at, selector, LONG, PROTECTED};
use core::arch::{asm, global_asm};

global_asm!(
    ".pushsection .rodata.columen_start, \"a\"",
    ".global columen_start_code",
    ".global columen_start_code_end",
    ".balign 16",
    "columen_start_code:",
    ".code16",
    "cli",
    "cld",
    // Data is read through the segment the code runs in: the page.
    "movw %cs, %ax",
    "movw %ax, %ds",
    // The page's address, kept for the code that follows.
    "xorl %ebx, %ebx",
    "movw %ax, %bx",
    "shll $4, %ebx",
    // A processor that comes here when another has been, halts.
    "movw $1, %ax",
    "xchgw %ax, {once}",
    "testw %ax, %ax",
    "jnz 9f",
    "lgdtl {table}",
    // Protected mode on; the cache as every other processor has it
    // (a reset turns it off).
    "movl %cr0, %eax",
    "andl $0x9fffffff, %eax",
    "orl $1, %eax",
    "movl %eax, %cr0",
    "ljmpl *{far_32}",
    "9:",
    "hlt",
    "jmp 9b",
    ".org columen_start_code + {protected}",
    ".code32",
    "movw ${data}, %ax",
    "movw %ax, %ds",
    "movw %ax, %es",
    "movw %ax, %ss",
    // Tables of four levels with 64-bit entries.
    "movl %cr4, %eax",
    "orl $0x20, %eax",
    "movl %eax, %cr4",
    "movl {root}(%ebx), %eax",
    "movl %eax, %cr3",
    // Long mode, and pages that are not run: the kernel's half has
    // them.
    "movl $0xc0000080, %ecx",
    "rdmsr",
    "orl $0x900, %eax",
    "wrmsr",
    // Paging on, and read-only pages read-only for the kernel too.
    "movl %cr0, %eax",
    "orl $0x80010000, %eax",
    "movl %eax, %cr0",
    "ljmpl *{far_64}(%ebx)",
    ".org columen_start_code + {long}",
    ".code64",
    "movl %ebx, %ebx",
    "movq {stack}(%rbx), %rsp",
    "movq {argument}(%rbx), %rdi",
    "movq {entry}(%rbx), %rax",
    "xorl %ebp, %ebp",
    // As a call leaves the stack: nothing returns there.
    "pushq $0",
    "jmp *%rax",
    "columen_start_code_end:",
    ".popsection",
    // Where a core waits for an interrupt. `STI` lets none in before
    // the instruction after it, so one is taken only once the core
    // has halted, and what the processor saves is the address of the
    // `CLI`: the one place in the kernel an interrupt may return to.
    ".pushsection .text.columen_entry, \"ax\"",
    ".global columen_idle",
    ".global columen_idled",
    ".balign 16",
    "columen_idle:",
    "sti",
    "hlt",
    "columen_idled:",
    "cli",
    "ret",
    ".popsection",
    once = const at::ONCE,
    table = const at::SEGMENT_TABLE,
    far_32 = const at::FAR_32,
    far_64 = const at::FAR_64,
    root = const at::ROOT,
    stack = const at::STACK,
    argument = const at::ARGUMENT,
    entry = const at::ENTRY,
    data = const selector::DATA,
    protected = const PROTECTED,
    long = const LONG,
    options(att_syntax),
);

// SAFETY: the function is the assembly above: it takes nothing,
// gives nothing back, and leaves the stack and every register as it
// found them.
unsafe extern "sysv64" {
    fn columen_idle();
}

/// The code a started processor begins in, to be copied to its page.
#[must_use]
pub fn code() -> &'static [u8] {
    let (from, to): (usize, usize);
    // SAFETY: the addresses of two symbols this module defines are
    // computed; nothing is read or written.
    unsafe {
        asm!(
            "lea {from}, [rip + columen_start_code]",
            "lea {to}, [rip + columen_start_code_end]",
            from = out(reg) from,
            to = out(reg) to,
            options(nomem, nostack, preserves_flags),
        );
    }
    let bytes = to.saturating_sub(from);
    // SAFETY: the two symbols are the first byte of the code above
    // and the byte after its last, in a section of the image that
    // is mapped to be read and that nothing writes.
    unsafe { core::slice::from_raw_parts(core::ptr::with_exposed_provenance(from), bytes) }
}

/// The address of the function a started processor goes on in.
#[must_use]
pub fn entry_of(entry: extern "sysv64" fn(u64) -> !) -> u64 {
    // A function's address is a number of the machine's width.
    entry as usize as u64
}

/// Where an interrupt taken while a core waits returns to.
#[must_use]
pub fn idled() -> u64 {
    let at: u64;
    // SAFETY: the address of a symbol this module defines is
    // computed; nothing is read or written.
    unsafe {
        asm!("lea {at}, [rip + columen_idled]", at = out(reg) at,
             options(nomem, nostack, preserves_flags));
    }
    at
}

impl Core {
    /// Wait for one interrupt, with interrupts on only while the
    /// core is halted, and come back with them off.
    ///
    /// The caller has the kernel's tables loaded on this core and
    /// holds nothing an interrupt's handler takes: not the kernel's
    /// lock.
    pub fn idle(&mut self) {
        // SAFETY: the function is the assembly above. An interrupt
        // taken in it is handled on this stack by `columen_trap`,
        // which returns to it only at the address after the `HLT`.
        unsafe { columen_idle() }
    }

    /// Load the kernel's own top table.
    ///
    /// # Safety
    /// `root` is the top table the boot core runs on, in which
    /// everything this code is made of is mapped where it is now:
    /// the image, this core's stack, the direct map.
    pub unsafe fn load_root(&mut self, root: u64) {
        // SAFETY: by this function's contract.
        unsafe {
            asm!("mov cr3, {}", in(reg) root, options(nostack, preserves_flags));
        }
    }
}

impl Direct {
    /// The address at which a core reaches what is at this physical
    /// address.
    #[must_use]
    pub fn address(&self, at: u64) -> Option<u64> {
        (at < self.bytes).then(|| DIRECT.checked_add(at)).flatten()
    }
}

/// What the core that started this one put at `address` for it, the
/// one word it was started with. `None` if the address is not one
/// of the direct map's, or not one a `T` can be at.
///
/// # Safety
/// The caller is the function a started processor goes on in, with
/// the word it was handed: a `T` was put there by [`Direct::keep`],
/// under a direct map this core has loaded, and is never written
/// again but through what `T` itself lets a shared reference
/// change.
#[must_use]
pub unsafe fn handed<T: Sync>(address: u64) -> Option<&'static T> {
    let at = address.checked_sub(DIRECT)?;
    let end = at.checked_add(u64::try_from(size_of::<T>()).ok()?)?;
    let aligned = address.is_multiple_of(u64::try_from(align_of::<T>()).ok()?);
    if at == 0 || end > MOST_DIRECT || !aligned {
        return None;
    }
    let from = core::ptr::with_exposed_provenance::<T>(usize::try_from(address).ok()?);
    // SAFETY: aligned and inside the direct map, which is mapped;
    // a `T` is there and stays, by the contract.
    unsafe { from.as_ref() }
}
