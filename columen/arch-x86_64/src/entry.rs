//! The code the processor enters at an exception or interrupt, and
//! what loads the tables that send it there (hardware layer design
//! §5b, H3-2 and H3-3).
//!
//! 256 stubs, 16 bytes apart, one for each vector: each pushes a
//! zero where the processor pushes no error code, pushes its vector,
//! and jumps to the one piece of code that saves the registers and
//! calls `columen_trap` with the address of what was saved
//! (`columen_hal::x86_64::descriptors::Frame`). When that returns, the
//! registers are restored from the same words and `IRETQ` goes back.
//! Which vectors have an error code is one number from the hardware
//! layer, the same its tests look at.
//!
//! `SYSCALL` has an entry of its own, since the processor gives it
//! nothing: it arrives on the program's stack. It takes the
//! kernel's stack from the core's page, which it finds through the
//! base `SWAPGS` exchanges GS for, pushes the words the processor
//! pushes at an interrupt and goes on with the others, under a
//! number no vector has. It is the only code of the kernel's that
//! uses GS, and it has the program's base back before it joins the
//! others.
//!
//! Only the kernel's image has this code: it names the function the
//! image defines.

use crate::{Core, Io};
use columen_hal::x86_64::descriptors::{
    Frame, FRAME_BYTES, FRAME_CS, FRAME_WORDS, GDT_WORDS, KERNEL_CODE, KERNEL_DATA, TASK,
    USER_CODE, USER_DATA, VECTORS, WITH_ERROR_CODE,
};
#[cfg(feature = "forbid-extended")]
use columen_hal::x86_64::features::control::Registers;
use columen_hal::x86_64::paging::{core_at, Stacks, CALL_TOP, KEPT_ABOVE, MOST_CORES, OWN_EACH};
use columen_hal::x86_64::registers::canonical;
use columen_hal::x86_64::syscall::{
    Entries, CALL, CALL_32, FMASK, KERNEL_GS_BASE, SCRATCH_AT, STACK_AT,
};
use core::arch::{asm, global_asm};

/// The bit of CR0 that says the floating-point and vector registers are
/// another task's: an instruction that uses one is fault 7.
#[cfg(feature = "forbid-extended")]
const TASK_SWITCHED: u64 = 1 << 3;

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
    // `SYSCALL` from 64-bit code. Interrupts are off (the flags the
    // processor cleared); a non-maskable interrupt, a machine check
    // or a single step that arrives here has a stack of its own and
    // does not touch GS.
    ".global columen_call",
    ".global columen_call_32",
    ".balign 16",
    "columen_call:",
    "swapgs",
    "movq %rsp, %gs:{scratch}",
    "movq %gs:{stack}, %rsp",
    "pushq ${user_data}",
    "pushq %gs:{scratch}",
    "swapgs",
    // The processor put the flags in R11 and the return address in
    // RCX.
    "pushq %r11",
    "pushq ${user_code}",
    "pushq %rcx",
    "pushq $0",
    "pushq ${call}",
    "jmp columen_entered",
    // `SYSCALL` from 32-bit code, which no program can be running.
    // The same, under another number.
    ".balign 16",
    "columen_call_32:",
    "swapgs",
    "movq %rsp, %gs:{scratch}",
    "movq %gs:{stack}, %rsp",
    "pushq ${user_data}",
    "pushq %gs:{scratch}",
    "swapgs",
    "pushq %r11",
    "pushq ${user_code}",
    "pushq %rcx",
    "pushq $0",
    "pushq ${call_32}",
    "jmp columen_entered",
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
    // An entry from a program is handled on the core's call stack,
    // with what was saved in the one place at its top: the debug
    // exception and the non-maskable interrupt arrive on stacks of
    // their own, and are moved. (Every other entry from a program
    // is there already.) The registers are saved, so any may be
    // used.
    "testb $3, {frame_cs}(%rsp)",
    "jz 2f",
    "movq %rsp, %rdi",
    "andq $-{own_each}, %rdi",
    "addq ${frame_at}, %rdi",
    "cmpq %rdi, %rsp",
    "je 2f",
    "movq %rsp, %rsi",
    "movl ${frame_words}, %ecx",
    "rep movsq",
    "leaq -{frame_bytes}(%rdi), %rsp",
    "2:",
    "movq %rsp, %rdi",
    // Every stack of a core is in the core's own stretch of
    // addresses: where that begins says which core this is.
    "movq %rsp, %rsi",
    "andq $-{own_each}, %rsi",
    "xorl %ebp, %ebp",
    "call columen_trap",
    ".global columen_leave",
    "columen_leave:",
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
    scratch = const SCRATCH_AT,
    stack = const STACK_AT,
    user_data = const USER_DATA,
    user_code = const USER_CODE,
    call = const CALL,
    call_32 = const CALL_32,
    own_each = const OWN_EACH,
    frame_cs = const FRAME_CS,
    frame_at = const CALL_TOP - KEPT_ABOVE - FRAME_BYTES,
    frame_words = const FRAME_WORDS,
    frame_bytes = const FRAME_BYTES,
    options(att_syntax)
);

// Loading the extended registers from a saved area: the one
// instruction of the kernel's whose fault it goes on from. The
// handler knows it by its address, `columen_restore_at`, and sends
// the processor on at `columen_restore_failed`, on the same stack,
// where the function returns zero instead of one.
#[cfg(not(feature = "standard-form"))]
macro_rules! restore_instruction {
    () => {
        "xrstors64 [rdi]"
    };
}
#[cfg(feature = "standard-form")]
macro_rules! restore_instruction {
    () => {
        "xrstor64 [rdi]"
    };
}
global_asm!(
    ".pushsection .text.columen_entry, \"ax\"",
    ".global columen_restore",
    ".global columen_restore_at",
    ".global columen_restore_failed",
    ".balign 16",
    "columen_restore:",
    "mov eax, esi",
    "columen_restore_at:",
    restore_instruction!(),
    "mov eax, 1",
    "ret",
    "columen_restore_failed:",
    "xor eax, eax",
    "ret",
    ".popsection",
);

// SAFETY: the function is the assembly above, which keeps to this
// signature: the area's address in the first argument, the mask's
// two halves in the second and third, one or zero back.
unsafe extern "sysv64" {
    fn columen_restore(area: u64, mask_low: u32, mask_high: u32) -> u64;
}

// Reading and writing a model-specific register the processor may
// not have, or may not take that value in: the two other
// instructions whose fault the kernel goes on from. The handler
// knows each by its address and sends the processor on at
// `columen_register_refused`, on the same stack, where the function
// returns zero instead of one. A read that was refused stores
// nothing.
global_asm!(
    ".pushsection .text.columen_entry, \"ax\"",
    ".global columen_register_read",
    ".global columen_register_read_at",
    ".global columen_register_write",
    ".global columen_register_write_at",
    ".global columen_register_refused",
    ".balign 16",
    "columen_register_read:",
    "mov ecx, edi",
    "columen_register_read_at:",
    "rdmsr",
    "shl rdx, 32",
    "or rax, rdx",
    "mov [rsi], rax",
    "mov eax, 1",
    "ret",
    "columen_register_write:",
    "mov ecx, edi",
    "mov eax, esi",
    "mov rdx, rsi",
    "shr rdx, 32",
    "columen_register_write_at:",
    "wrmsr",
    "mov eax, 1",
    "ret",
    "columen_register_refused:",
    "xor eax, eax",
    "ret",
    ".popsection",
);

// SAFETY: the functions are the assembly above, which keeps to these
// signatures: the register's number in the first argument; where to
// store what it holds, or the value to write, in the second; one or
// zero back.
unsafe extern "sysv64" {
    fn columen_register_read(number: u32, into: *mut u64) -> u64;
    fn columen_register_write(number: u32, value: u64) -> u64;
}

/// The one place the kernel may fault and go on: the address of the
/// instruction that loads extended registers, and where to go on if
/// the processor refuses what it was given.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Restore {
    /// The instruction.
    pub at: u64,
    /// Where the function returns "refused".
    pub failed: u64,
}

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

    /// Where the two instructions are that read and write a
    /// register the processor may refuse, the read first; both go on
    /// at the same place.
    #[must_use]
    pub fn refusable(&self) -> [Restore; 2] {
        let (read, write, failed): (u64, u64, u64);
        // SAFETY: the addresses of three symbols this module defines
        // are computed; nothing is read or written.
        unsafe {
            asm!(
                "lea {read}, [rip + columen_register_read_at]",
                "lea {write}, [rip + columen_register_write_at]",
                "lea {failed}, [rip + columen_register_refused]",
                read = out(reg) read,
                write = out(reg) write,
                failed = out(reg) failed,
                options(nomem, nostack, preserves_flags),
            );
        }
        [Restore { at: read, failed }, Restore { at: write, failed }]
    }

    /// Where the instruction is that loads extended registers.
    #[must_use]
    pub fn recoverable(&self) -> Restore {
        let (at, failed): (u64, u64);
        // SAFETY: the addresses of two symbols this module defines
        // are computed; nothing is read or written.
        unsafe {
            asm!(
                "lea {at}, [rip + columen_restore_at]",
                "lea {failed}, [rip + columen_restore_failed]",
                at = out(reg) at,
                failed = out(reg) failed,
                options(nomem, nostack, preserves_flags),
            );
        }
        Restore { at, failed }
    }

    /// Where the entries of `SYSCALL` are.
    #[must_use]
    pub fn calls(&self) -> Entries {
        calls()
    }

    /// The bases of FS and GS as the interrupted code had them. The
    /// kernel uses neither.
    #[must_use]
    pub fn bases(&self) -> (u64, u64) {
        bases()
    }

    /// The base the entry of `SYSCALL` exchanges GS for.
    #[must_use]
    pub fn exchanged_base(&self) -> u64 {
        let (low, high): (u32, u32);
        // SAFETY: reading this register changes nothing; every
        // 64-bit processor has it; the entry code runs in ring 0.
        unsafe {
            asm!("rdmsr", in("ecx") KERNEL_GS_BASE, out("eax") low, out("edx") high,
                 options(nomem, nostack, preserves_flags));
        }
        u64::from(high) << 32 | u64::from(low)
    }

    /// The flags the processor clears at `SYSCALL`, as the register
    /// has them now.
    #[must_use]
    pub fn call_mask(&self) -> u64 {
        let (low, high): (u32, u32);
        // SAFETY: reading this register changes nothing; every
        // 64-bit processor has it; the entry code runs in ring 0.
        unsafe {
            asm!("rdmsr", in("ecx") FMASK, out("eax") low, out("edx") high,
                 options(nomem, nostack, preserves_flags));
        }
        u64::from(high) << 32 | u64::from(low)
    }

    /// What the image keeps in the last word of this core's call
    /// stack: the address of a `T`, or nothing yet. `own` is what
    /// the entry code passed as its second argument and `frame` its
    /// first. Nothing unless the frame is the one at the top of that
    /// core's call stack, where the entry code puts every entry from
    /// a program: an entry on another stack, or deeper in this one,
    /// interrupted the kernel, which may be using the `T`.
    ///
    /// # Safety
    /// The word is zero or the address of a `T` that lives as long
    /// as the kernel runs. Whoever wrote the word left the kernel's
    /// own code for good afterwards, and uses the `T` only through
    /// this function.
    #[must_use]
    pub unsafe fn kept<T>(&mut self, own: u64, frame: &Frame) -> Option<&mut T> {
        let stacks = Stacks::of(core_at(own, MOST_CORES)?)?;
        if core::ptr::from_ref(frame).addr() as u64 != stacks.frame() {
            return None;
        }
        // SAFETY: `own` is the start of a core's stretch of
        // addresses, so the word is the last of that core's call
        // stack, which the boot mapped; the frame the entry code
        // passed lies just below it, so the stack is the one this
        // entry runs on.
        let address =
            unsafe { core::ptr::with_exposed_provenance::<u64>(stacks.kept() as usize).read() };
        if address == 0 {
            return None;
        }
        // SAFETY: by this function's contract; the frame's place
        // says no other entry is being handled on this core.
        unsafe { core::ptr::with_exposed_provenance_mut::<T>(address as usize).as_mut() }
    }

    /// Whether the interrupt table the processor has loaded is the
    /// kernel's own (`columen_hal::x86_64::paging::INTERRUPT_TABLE`) and not
    /// the first one of the boot. The boot maps the page of the
    /// stop's word in the same step as that table, so where this is
    /// true the word can be reached, whatever stack the entry is on.
    #[must_use]
    pub fn own_tables(&self) -> bool {
        let mut said = [0u8; 10];
        // SAFETY: SIDT stores ten bytes, the limit and the base of
        // the loaded interrupt table, at the address given, which is
        // this array's; it changes nothing else and is allowed in
        // ring 0 whatever the processor's settings.
        unsafe {
            asm!("sidt [{}]", in(reg) said.as_mut_ptr(), options(nostack, preserves_flags));
        }
        let mut base = [0u8; 8];
        for (to, from) in base.iter_mut().zip(said.iter().skip(2)) {
            *to = *from;
        }
        let limit = u16::from_le_bytes([said[0], said[1]]);
        // Both words: the limit is the one this module loads with
        // that table.
        u64::from_le_bytes(base) == columen_hal::x86_64::paging::INTERRUPT_TABLE
            && usize::from(limit) == VECTORS * 16 - 1
    }

    /// Tell the interrupt controller that the interrupt being
    /// handled was: it holds back every other of that priority or
    /// lower until then.
    pub fn handled(&mut self) {
        // SAFETY: the register takes only 0 and changes nothing but
        // which interrupt the controller holds back; the boot put
        // the controller in the mode that has it as a register
        // before any interrupt could be taken.
        unsafe {
            asm!("wrmsr", in("ecx") columen_hal::x86_64::apic::msr::END, in("eax") 0u32, in("edx") 0u32,
                 options(nomem, nostack, preserves_flags));
        }
    }

    /// Stop this core for good.
    pub fn halt(&mut self) {
        // SAFETY: HLT changes no state; the entry code runs in ring 0.
        unsafe {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
}

/// Where the entries of `SYSCALL` are.
fn calls() -> Entries {
    let (call, call_32): (u64, u64);
    // SAFETY: the addresses of two symbols this module defines are
    // computed; nothing is read or written.
    unsafe {
        asm!(
            "lea {call}, [rip + columen_call]",
            "lea {call_32}, [rip + columen_call_32]",
            call = out(reg) call,
            call_32 = out(reg) call_32,
            options(nomem, nostack, preserves_flags),
        );
    }
    Entries { call, call_32 }
}

/// The bases of FS and GS.
fn bases() -> (u64, u64) {
    let (fs, gs): (u64, u64);
    // SAFETY: the two instructions read a register each and change
    // nothing; the boot turned them on (CR4.FSGSBASE) after it
    // found the processor to have them.
    unsafe {
        asm!("rdfsbase {fs}", "rdgsbase {gs}", fs = out(reg) fs, gs = out(reg) gs,
             options(nomem, nostack, preserves_flags));
    }
    (fs, gs)
}

impl Core {
    /// Where the entries of `SYSCALL` are.
    #[must_use]
    pub fn calls(&self) -> Entries {
        calls()
    }

    /// The bases of FS and GS.
    #[must_use]
    pub fn bases(&self) -> (u64, u64) {
        bases()
    }

    /// Give FS and GS these bases, for the thread that runs next.
    /// `false`, and nothing done, if the processor would not take
    /// one of them.
    pub fn set_bases(&mut self, fs: u64, gs: u64) -> bool {
        if !canonical(fs) || !canonical(gs) {
            return false;
        }
        // SAFETY: the two instructions write a register each, with
        // values the processor takes (checked above); the kernel
        // uses neither register, so whatever they are is the
        // program's own matter. The boot turned the instructions on.
        unsafe {
            asm!("wrfsbase {fs}", "wrgsbase {gs}", fs = in(reg) fs, gs = in(reg) gs,
                 options(nomem, nostack, preserves_flags));
        }
        true
    }

    /// Leave the kernel's own code for good: restore every register
    /// from `frame` and go where it says.
    ///
    /// # Safety
    /// `frame` is what `columen_hal::x86_64::registers::leave` made, so that
    /// the processor takes it and what runs is a program; the tables
    /// loaded map that program; and the caller's stack holds nothing
    /// that is used again but through
    /// [`Entered::kept`]. The next code of the kernel's to run is an
    /// entry.
    pub unsafe fn leave(frame: &Frame) -> ! {
        // SAFETY: by the contract above. The words are read through
        // the stack pointer by the same code that ends every entry;
        // interrupts are off until the last instruction loads the
        // program's flags.
        unsafe {
            asm!(
                "mov rsp, {frame}",
                "jmp columen_leave",
                frame = in(reg) core::ptr::from_ref(frame),
                options(noreturn),
            );
        }
    }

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
    /// `segments`, whose words are `columen_hal::x86_64::descriptors::gdt`'s,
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
        // SAFETY: there are two callers. `columen_kernel::boot`,
        // after it wrote both tables with the hardware layer's words
        // and looked at the mapping of every page they name; and the
        // image's first lines, with the tables of
        // `columen_hal::x86_64::descriptors::Early`, filled for the address
        // they are at, in memory of the loader's stack that is
        // mapped writable and kept for good. In both: the code
        // segment is 64-bit code for ring 0, as the one running; the
        // data segment is loaded into SS, DS and ES, nothing into FS
        // and GS, and no local segment table; the task state segment is there, not busy, and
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
                "lldt {none:x}",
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

    /// Where a saved area at this physical address is for the
    /// processor: through the direct map, whole inside it, and at a
    /// multiple of 64 bytes as the instructions ask.
    fn area(&self, area: u64) -> Option<u64> {
        let end = area.checked_add(4096)?;
        if end > self.direct() || !area.is_multiple_of(64) {
            return None;
        }
        columen_hal::x86_64::paging::DIRECT.checked_add(area)
    }

    /// From here on an instruction that uses a floating-point or
    /// vector register is a fault (the bit in CR0 for a task whose
    /// registers are not loaded): the kernel uses none, and a kernel
    /// that checks itself has the processor hold it to that. Not in
    /// a kernel to run, which would write the register twice at each
    /// entry.
    #[cfg(feature = "forbid-extended")]
    #[inline(never)]
    pub fn forbid_extended(&mut self) {
        let now = self.cr0();
        self.set_cr0(now | TASK_SWITCHED);
    }

    /// The opposite, for the save, the load and the way out to a
    /// program. Says whether they were forbidden.
    #[cfg(feature = "forbid-extended")]
    #[inline(never)]
    pub fn allow_extended(&mut self) -> bool {
        let now = self.cr0();
        self.set_cr0(now & !TASK_SWITCHED);
        now & TASK_SWITCHED != 0
    }

    /// Use the registers the kernel must not use, for a smoke image
    /// that shows the processor refuses it.
    #[cfg(feature = "touch-extended")]
    #[inline(never)]
    pub fn touch_extended(&mut self) {
        // SAFETY: the instruction forgets which x87 exceptions are
        // pending and changes nothing else. A smoke image runs it to
        // be stopped at it.
        unsafe {
            asm!("fnclex", options(nomem, nostack, preserves_flags));
        }
    }

    /// Save the extended registers `mask` names into the page at
    /// this physical address. Nothing is saved if the page is not
    /// under the direct map.
    pub fn save(&mut self, area: u64, mask: u64) {
        let Some(at) = self.area(area) else { return };
        #[cfg(feature = "forbid-extended")]
        let forbidden = self.allow_extended();
        let (low, high) = ((mask & 0xffff_ffff) as u32, (mask >> 32) as u32);
        // SAFETY: the instruction writes at most a page at `at`,
        // which `area` found to be inside the direct map. The caller
        // is the hardware layer's machine or a test image, with an
        // area of a thread object or of the kernel's own: memory no
        // Rust object lives in. The mask is the one XCR0 was set to,
        // whose saved form the boot checked to fit a page.
        #[cfg(not(feature = "standard-form"))]
        unsafe {
            asm!("xsaves64 [{}]", in(reg) at, in("eax") low, in("edx") high, options(nostack));
        }
        // SAFETY: as above, in the standard form.
        #[cfg(feature = "standard-form")]
        unsafe {
            asm!("xsave64 [{}]", in(reg) at, in("eax") low, in("edx") high, options(nostack));
        }
        #[cfg(feature = "forbid-extended")]
        if forbidden {
            self.forbid_extended();
        }
    }

    /// Load the extended registers `mask` names from the page at
    /// this physical address. `false` if the processor refused what
    /// is there, or the page is not under the direct map: then
    /// nothing was loaded.
    pub fn restore(&mut self, area: u64, mask: u64) -> bool {
        let Some(at) = self.area(area) else {
            return false;
        };
        let (low, high) = ((mask & 0xffff_ffff) as u32, (mask >> 32) as u32);
        #[cfg(feature = "forbid-extended")]
        let forbidden = self.allow_extended();
        // SAFETY: the instruction reads at most a page at `at`,
        // inside the direct map. It changes only the registers the
        // kernel itself never uses (the kernel is built without
        // them). If the processor refuses the area it raises a
        // general protection fault at `columen_restore_at`, which
        // the handler turns into the function's other return.
        let loaded = unsafe { columen_restore(at, low, high) };
        #[cfg(feature = "forbid-extended")]
        if forbidden {
            self.forbid_extended();
        }
        loaded == 1
    }

    /// What a model-specific register holds, or `None` if the
    /// processor refuses the read: it has no such register, or a
    /// hypervisor does not let it be read. Only with the kernel's
    /// interrupt table loaded and its entry telling the trap code
    /// where the read is ([`Entered::refusable`]): without, the
    /// refusal is a fault of the kernel's own and stops the machine.
    #[must_use]
    pub fn msr_if_there(&self, number: u32) -> Option<u64> {
        let mut held = 0u64;
        // SAFETY: RDMSR changes nothing, whatever the register. If
        // the processor refuses it raises a general protection fault
        // at `columen_register_read_at`, which the handler turns
        // into the function's other return, before anything is
        // stored. The pointer is to a local that lives through the
        // call.
        let read = unsafe { columen_register_read(number, &raw mut held) };
        (read == 1).then_some(held)
    }

    /// Write one of the registers the kernel may write and be
    /// refused, or `false` if the processor refuses the write (as
    /// [`Core::msr_if_there`]). There is no such write of a register
    /// by its number.
    pub fn set_msr_if_taken(
        &mut self,
        which: columen_hal::x86_64::features::Refusable,
        value: u64,
    ) -> bool {
        // SAFETY: the register is one of
        // `columen_hal::x86_64::features::Refusable`, none of which any
        // entry into the kernel or any table of its rests on: a
        // setting of how one instruction orders, and for a test
        // image a number no processor has. If the processor refuses
        // it raises a general protection fault at
        // `columen_register_write_at` and nothing was written; the
        // handler turns that into the function's other return.
        let wrote = unsafe { columen_register_write(which.number(), value) };
        wrote == 1
    }

    /// Run an instruction that is none. For a smoke image, which
    /// shows that a fault of the kernel's stops the machine and says
    /// where.
    #[cfg(feature = "test")]
    pub fn undefined(&mut self) {
        // SAFETY: UD2 is defined to raise the invalid opcode
        // exception and do nothing else.
        unsafe {
            asm!("ud2", options(nomem, nostack));
        }
    }

    /// Raise the debug exception from where the kernel is. For a
    /// smoke image, which shows where a stack of an exception's own
    /// ends.
    #[cfg(feature = "test")]
    pub fn debug_trap(&mut self) {
        // SAFETY: the instruction (INT1) is defined to raise the
        // debug exception as a trap and do nothing else; the entry
        // the exception goes to is the kernel's own.
        unsafe {
            asm!(".byte 0xf1", options(nomem));
        }
    }
}

/// The frame type, for the image's `columen_trap`.
pub type Saved = Frame;

/// The core as the hardware layer's machine drives it.
impl columen_hal::x86_64::Cpu for Core {
    fn write_root(&mut self, table: columen_hal::x86_64::TopTable) {
        // SAFETY: only the hardware layer's machine makes a
        // `TopTable`: the kernel's own top table, or one whose upper
        // half the kernel copied from it. The kernel's image, its
        // stacks and the direct map are in that half, so everything
        // the running code is made of stays mapped as it was.
        unsafe {
            asm!("mov cr3, {}", in(reg) table.address(), options(nostack, preserves_flags));
        }
    }

    fn read_root(&self) -> u64 {
        let root: u64;
        // SAFETY: a read of the root register changes nothing, and
        // the code that has a `Core` runs at the kernel's privilege.
        unsafe {
            asm!("mov {}, cr3", out(reg) root, options(nomem, nostack, preserves_flags));
        }
        root
    }

    fn forget_page(&mut self, vaddr: u64) {
        // SAFETY: INVLPG reads no memory and changes no state but
        // what the processor remembers of one page's translation,
        // which it finds again in the tables; an address that is
        // none is no fault. Ring 0 by the contract of `take`.
        unsafe {
            asm!("invlpg [{}]", in(reg) vaddr, options(nostack, preserves_flags));
        }
    }

    fn read_msr(&self, msr: u32) -> u64 {
        // The hardware layer's machine reads the registers of the
        // local interrupt controller that say what is in service,
        // which the controller has in the mode the boot put it in.
        columen_hal::x86_64::features::control::Registers::msr(self, msr)
    }

    fn time(&self) -> u64 {
        Core::time(self)
    }

    fn write_msr(&mut self, msr: u32, value: u64) {
        let low = (value & 0xffff_ffff) as u32;
        let high = (value >> 32) as u32;
        // SAFETY: the callers are the hardware layer's machine,
        // which writes four registers: the predictor command, only
        // where the boot found that the processor has it, the
        // interrupt command of the local controller, to tell a core
        // that has started to look at its records, the same
        // controller's end-of-interrupt register, which takes only
        // 0, and the count at which this core's timer interrupts,
        // which the boot found the processor has and which takes
        // any count; and the image,
        // which writes that same command to start another
        // processor (`columen_hal::x86_64::apic::start`). Neither changes
        // what memory or a register of this code holds.
        unsafe {
            asm!("wrmsr", in("ecx") msr, in("eax") low, in("edx") high,
                 options(nostack, preserves_flags));
        }
    }

    fn save(&mut self, area: u64, mask: u64) {
        Core::save(self, area, mask);
    }

    fn restore(&mut self, area: u64, mask: u64) -> bool {
        Core::restore(self, area, mask)
    }

    fn fill_return_stack(&mut self) {
        // SAFETY: the function is the assembly below. It changes one
        // register the calling convention gives it and leaves the
        // stack as it found it.
        unsafe { columen_fill_returns() }
    }

    fn load_word(&self, at: u64) -> u64 {
        use columen_hal::ram::Words;
        self.memory().load(at)
    }

    fn store_word(&mut self, at: u64, word: u64) {
        use columen_hal::ram::Words;
        self.memory().store(at, word);
    }

    // A unit's registers, for the machine that drives it after the
    // boot: 8 bytes on a multiple of 8 inside the unit's 512 KiB.
    // The machine's units are the ones the boot started, whose
    // registers it mapped; it names no other address.
    fn load_register(&self, unit: u64, offset: u64) -> u64 {
        use columen_hal::devices::Raw;
        match crate::Devices::unit_register(unit, offset) {
            Some(at) => crate::Devices::of_the_boot().read64(at),
            None => u64::MAX,
        }
    }

    // Configuration space, for the machine that reads a group's path
    // again: the addresses are the ones the boot read there and
    // kept, inside what it mapped.
    fn load_config(&self, at: u64) -> u32 {
        use columen_hal::devices::Raw;
        crate::Devices::of_the_boot().read32(at)
    }

    fn store_register(&mut self, unit: u64, offset: u64, word: u64) {
        use columen_hal::devices::Raw;
        if let Some(at) = crate::Devices::unit_register(unit, offset) {
            crate::Devices::of_the_boot().write64(at, word);
        }
    }

    fn port_in(&mut self, port: u16, width: columen_abi::ports::Width) -> u32 {
        self.io().read_wide(port, width)
    }

    fn port_out(&mut self, port: u16, width: columen_abi::ports::Width, value: u32) {
        self.io().write_wide(port, width, value);
    }
}

// Thirty-two calls whose returns are never taken: each leaves its
// address in the return predictor, over whatever a program put there,
// and behind each is a loop that only a wrong prediction could reach
// and that goes nowhere. The return addresses they pushed are taken
// off again before the one real return. A function of its own, so
// that the check of stack frames knows where calls into the middle
// of a function are meant (`scripts/columen-frames.py`).
global_asm!(
    ".pushsection .text.columen_fill_returns, \"ax\"",
    ".global columen_fill_returns",
    ".type columen_fill_returns, @function",
    "columen_fill_returns:",
    "mov ecx, 16",
    "2:",
    "call 3f",
    "4:",
    "pause",
    "lfence",
    "jmp 4b",
    "3:",
    "call 5f",
    "6:",
    "pause",
    "lfence",
    "jmp 6b",
    "5:",
    "dec ecx",
    "jnz 2b",
    "add rsp, 256",
    "ret",
    ".size columen_fill_returns, . - columen_fill_returns",
    ".popsection",
);

// SAFETY: the symbol is defined by the assembly above, which keeps
// the calling convention: it changes RCX and the flags only.
unsafe extern "sysv64" {
    fn columen_fill_returns();
}
