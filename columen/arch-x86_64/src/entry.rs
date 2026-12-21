//! The code the processor enters at an exception or interrupt, and
//! what loads the tables that send it there (hardware layer design
//! §5b, H3-2 and H3-3).
//!
//! 256 stubs, 16 bytes apart, one for each vector: each pushes a
//! zero where the processor pushes no error code, pushes its vector,
//! and jumps to the one piece of code that saves the registers and
//! calls `columen_trap` with the address of what was saved
//! (`columen_hal::descriptors::Frame`). When that returns, the
//! registers are restored from the same words and `IRETQ` goes back.
//! Which vectors have an error code is one number from the hardware
//! layer, the same its tests look at.
//!
//! Only the kernel's image has this code: it names the function the
//! image defines.

use crate::{Core, Io};
use columen_hal::descriptors::{
    Frame, GDT_WORDS, KERNEL_CODE, KERNEL_DATA, TASK, VECTORS, WITH_ERROR_CODE,
};
use core::arch::{asm, global_asm};

/// How far apart the stubs are.
pub const STUB_BYTES: u64 = 16;

global_asm!(
    ".pushsection .text.columen_entry, \"ax\"",
    ".global columen_stubs",
    ".balign 16",
    "columen_stubs:",
    ".set columen_vector, 0",
    ".rept 256",
    ".balign 16",
    ".if columen_vector < 32",
    ".if (({with} >> columen_vector) & 1) == 0",
    "pushq $0",
    ".endif",
    ".else",
    "pushq $0",
    ".endif",
    "pushq $columen_vector",
    "jmp columen_entered",
    ".set columen_vector, columen_vector + 1",
    ".endr",
    ".balign 16",
    "columen_entered:",
    // The order of `Frame`, highest address first.
    "pushq %rax",
    "pushq %rbx",
    "pushq %rcx",
    "pushq %rdx",
    "pushq %rsi",
    "pushq %rdi",
    "pushq %rbp",
    "pushq %r8",
    "pushq %r9",
    "pushq %r10",
    "pushq %r11",
    "pushq %r12",
    "pushq %r13",
    "pushq %r14",
    "pushq %r15",
    // What compiled code takes for granted: strings go upwards, and
    // user memory is not to be touched (the interrupted code may
    // have had either otherwise).
    "cld",
    "clac",
    "movq %rsp, %rdi",
    "xorl %ebp, %ebp",
    "call columen_trap",
    "popq %r15",
    "popq %r14",
    "popq %r13",
    "popq %r12",
    "popq %r11",
    "popq %r10",
    "popq %r9",
    "popq %r8",
    "popq %rbp",
    "popq %rdi",
    "popq %rsi",
    "popq %rdx",
    "popq %rcx",
    "popq %rbx",
    "popq %rax",
    // The vector and the error code.
    "addq $16, %rsp",
    "iretq",
    ".popsection",
    with = const WITH_ERROR_CODE,
    options(att_syntax)
);

/// What `LGDT` and `LIDT` read: a table's last byte and its address.
#[repr(C, packed)]
struct Pointer {
    limit: u16,
    base: u64,
}

/// The core, inside the function the entry code calls.
#[derive(Debug)]
pub struct Entered(());

impl Entered {
    /// The core, entered.
    ///
    /// # Safety
    /// The caller is `columen_trap`, called by the entry code of
    /// this module, and the value does not outlive that call.
    #[must_use]
    pub const unsafe fn take() -> Entered {
        Entered(())
    }

    /// The I/O ports. Whatever was writing to a port when the entry
    /// happened is not running now.
    #[must_use]
    pub const fn io(&self) -> Io {
        Io(())
    }

    /// The address the last page fault was about.
    #[must_use]
    pub fn fault_address(&self) -> u64 {
        let value: u64;
        // SAFETY: reading CR2 changes nothing; the entry code runs in
        // ring 0.
        unsafe {
            asm!("mov {}, cr2", out(reg) value, options(nomem, nostack, preserves_flags));
        }
        value
    }

    /// What the debug status register says, which is then set back
    /// to say nothing: the processor only ever adds to it.
    pub fn debug_status(&mut self) -> u64 {
        let value: u64;
        // SAFETY: reading DR6 changes nothing; the entry code runs in
        // ring 0, and the kernel never sets the bit that guards the
        // debug registers.
        unsafe {
            asm!("mov {}, dr6", out(reg) value, options(nomem, nostack, preserves_flags));
        }
        // SAFETY: the value is the register's own after a reset
        // (every status bit clear, the bits that read as one set);
        // nothing reads the register but this function.
        unsafe {
            asm!("mov dr6, {}", in(reg) 0xffff_0ff0u64, options(nomem, nostack, preserves_flags));
        }
        value
    }

    /// Stop this core for good.
    pub fn halt(&mut self) {
        // SAFETY: HLT changes no state; the entry code runs in ring 0.
        unsafe {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
}

impl Core {
    /// Where the entry code of a vector is.
    #[must_use]
    pub fn entry(&self, vector: u8) -> u64 {
        let first: u64;
        // SAFETY: the address of a symbol this module defines is
        // computed; nothing is read or written.
        unsafe {
            asm!("lea {}, [rip + columen_stubs]", out(reg) first,
                 options(nomem, nostack, preserves_flags));
        }
        first.saturating_add(u64::from(vector).saturating_mul(STUB_BYTES))
    }

    /// Tell the processor of its tables: the segment table at
    /// `segments`, whose words are `columen_hal::descriptors::gdt`'s,
    /// and the interrupt table at `interrupts`. The segment
    /// registers are loaded from the new table, and the task
    /// register with its task state segment.
    pub fn load_tables(&mut self, segments: u64, interrupts: u64) {
        let segment_table = Pointer {
            limit: (GDT_WORDS * 8 - 1) as u16,
            base: segments,
        };
        let interrupt_table = Pointer {
            limit: (VECTORS * 16 - 1) as u16,
            base: interrupts,
        };
        // SAFETY: the one caller is `columen_kernel::boot`, after it
        // wrote both tables with the hardware layer's words and
        // looked at the mapping of every page they name: the code
        // segment is 64-bit code for ring 0, as the one running; the
        // data segment is loaded into SS, DS and ES, nothing into FS
        // and GS; the task state segment is there, not busy, and
        // names mapped stacks; every gate of the interrupt table
        // leads to a stub of this module. The far return goes to the
        // next instruction with the new code segment. Both pointers
        // live until the block ends.
        unsafe {
            asm!(
                "lgdt [{segments}]",
                "push {code}",
                "lea {next}, [rip + 2f]",
                "push {next}",
                "retfq",
                "2:",
                "mov ss, {data:x}",
                "mov ds, {data:x}",
                "mov es, {data:x}",
                "mov fs, {none:x}",
                "mov gs, {none:x}",
                "ltr {task:x}",
                "lidt [{interrupts}]",
                segments = in(reg) &raw const segment_table,
                interrupts = in(reg) &raw const interrupt_table,
                code = in(reg) u64::from(KERNEL_CODE),
                next = out(reg) _,
                data = in(reg) KERNEL_DATA,
                none = in(reg) 0u16,
                task = in(reg) TASK,
                options(preserves_flags),
            );
        }
    }

    /// Go on, on another stack, in a function that does not return.
    ///
    /// # Safety
    /// `top` is the address just above a stack that is mapped
    /// writable, a multiple of 16, and nothing else uses it. What is
    /// on the stack in use now is not used again, but for `with`.
    pub unsafe fn run_on<T>(top: u64, with: &mut T, then: extern "sysv64" fn(&mut T) -> !) -> ! {
        // SAFETY: by the contract above. The call leaves the stack
        // as a function expects it at its entry.
        unsafe {
            asm!(
                "mov rsp, {top}",
                "xor ebp, ebp",
                "call {then}",
                "ud2",
                top = in(reg) top,
                then = in(reg) then,
                in("rdi") with,
                options(noreturn),
            );
        }
    }

    /// Run one instruction with the trap flag set: the processor
    /// reports a single step. For a smoke image, which shows that
    /// the kernel takes it and goes on.
    #[cfg(feature = "smoke")]
    pub fn step(&mut self) {
        // SAFETY: the flags are pushed, changed in one bit and
        // popped; the debug exception that follows is the kernel's
        // to handle, and its tables are loaded before a smoke image
        // calls this.
        unsafe {
            asm!("pushfq", "or qword ptr [rsp], 0x100", "popfq", "nop");
        }
    }

    /// Run an instruction that is none. For a smoke image, which
    /// shows that a fault of the kernel's stops the machine and says
    /// where.
    #[cfg(feature = "smoke")]
    pub fn undefined(&mut self) {
        // SAFETY: UD2 is defined to raise the invalid opcode
        // exception and do nothing else.
        unsafe {
            asm!("ud2", options(nomem, nostack));
        }
    }
}

/// The frame type, for the image's `columen_trap`.
pub type Saved = Frame;
