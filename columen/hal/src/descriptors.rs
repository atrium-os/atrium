//! The processor's own tables on x86-64, as words: the segment
//! table (GDT), the task state segment (TSS) and the interrupt table
//! (IDT). What each word must be is decided here and tested on a
//! host; the architecture crate only loads them (hardware layer
//! design §5b, H3-2).
//!
//! The rules they hold: no segment for 32-bit code, so no thread can
//! be in that mode; no I/O port for anybody (the I/O map lies beyond
//! the segment's limit); every gate of the interrupt table is for
//! privilege level 0, so a user's `INT n` is a fault and never an
//! entry; the non-maskable interrupt, the double fault, the machine
//! check and the debug exception each have a stack of their own.

/// The selector of the kernel's code segment.
pub const KERNEL_CODE: u16 = 0x08;
/// The selector of the kernel's data segment. `SYSCALL` takes it to
/// be the one after the code's.
pub const KERNEL_DATA: u16 = 0x10;
/// The selector of user data, with privilege level 3.
pub const USER_DATA: u16 = 0x18 | 3;
/// The selector of user code, with privilege level 3.
pub const USER_CODE: u16 = 0x20 | 3;
/// The selector of the task state segment.
pub const TASK: u16 = 0x28;

/// The words of a segment table.
pub const GDT_WORDS: usize = 7;
/// The bytes of a task state segment, and the words they are kept in.
pub const TSS_BYTES: u16 = 104;
/// See [`TSS_BYTES`].
pub const TSS_WORDS: usize = 13;
const _: () = assert!(TSS_WORDS * 8 == 104 && TSS_BYTES == 104);
/// The entries of an interrupt table, two words each.
pub const VECTORS: usize = 256;

/// The stacks of their own, by their number in the task state
/// segment (1 to 7; 0 is "the stack in use").
pub mod stack {
    /// The non-maskable interrupt's.
    pub const NMI: u8 = 1;
    /// The double fault's.
    pub const DOUBLE_FAULT: u8 = 2;
    /// The machine check's.
    pub const MACHINE_CHECK: u8 = 3;
    /// The debug exception's (review finding C-H3-1: a user's trap
    /// flag brings it to the first instruction of the `SYSCALL`
    /// entry, where the stack pointer is still the user's).
    pub const DEBUG: u8 = 4;
}

/// The vectors the processor itself uses that matter here.
pub mod vector {
    /// The debug exception, and `INT1`.
    pub const DEBUG: u8 = 1;
    /// The non-maskable interrupt.
    pub const NMI: u8 = 2;
    /// The double fault.
    pub const DOUBLE_FAULT: u8 = 8;
    /// The page fault.
    pub const PAGE_FAULT: u8 = 14;
    /// The machine check.
    pub const MACHINE_CHECK: u8 = 18;
}

/// The vectors for which the processor pushes an error code, one bit
/// each. The entry stubs are assembled from this number, so that
/// they and [`has_error_code`] cannot disagree.
pub const WITH_ERROR_CODE: u32 = 1 << 8
    | 1 << 10
    | 1 << 11
    | 1 << 12
    | 1 << 13
    | 1 << 14
    | 1 << 17
    | 1 << 21
    | 1 << 29
    | 1 << 30;

/// Whether the processor pushes an error code for this vector.
#[must_use]
pub const fn has_error_code(vector: u8) -> bool {
    vector < 32 && WITH_ERROR_CODE >> vector & 1 == 1
}

/// What the entry code leaves on the stack, lowest address first:
/// the registers it saved, the vector and error code (a zero where
/// the processor pushes none), and what the processor pushed. The
/// entry code restores from the same words, so a change made here is
/// a change to what runs next.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[allow(missing_docs)]
pub struct Frame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    /// Which entry of the interrupt table.
    pub vector: u64,
    /// The processor's error code, or zero.
    pub error: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

/// The words of a [`Frame`]. With the processor's own alignment of
/// the stack before it pushes, an even number of words leaves the
/// stack as a call needs it.
pub const FRAME_WORDS: usize = 22;
/// The bytes of a [`Frame`].
pub const FRAME_BYTES: u64 = 176;
const _: () = assert!(core::mem::size_of::<Frame>() == 176);
/// Where in a [`Frame`] the code segment is, in bytes: the entry
/// code looks there for where an entry came from.
pub const FRAME_CS: u64 = 18 * 8;
const _: () = assert!(core::mem::offset_of!(Frame, cs) == 144);
const _: () =
    assert!(core::mem::size_of::<Frame>() == FRAME_WORDS * 8 && FRAME_WORDS.is_multiple_of(2));

/// Bits of the flags register.
pub mod flag {
    /// Trap after one instruction.
    pub const TRAP: u64 = 1 << 8;
    /// Interrupts are let in.
    pub const INTERRUPTS: u64 = 1 << 9;
    /// String instructions go downwards.
    pub const DIRECTION: u64 = 1 << 10;
    /// The task is nested in another: `IRET` would go back to it,
    /// which in 64-bit mode is a fault.
    pub const NESTED_TASK: u64 = 1 << 14;
    /// Do not stop at the breakpoint of the next instruction.
    pub const RESUME: u64 = 1 << 16;
    /// In a program: check alignment. In the kernel: user memory may
    /// be touched.
    pub const ALIGNMENT_CHECK: u64 = 1 << 18;
    /// The program may change this one freely; it says `CPUID` is
    /// there.
    pub const IDENTIFICATION: u64 = 1 << 21;
}

/// Bits of the debug status register (DR6).
pub mod debug {
    /// One of the four breakpoints was met.
    pub const BREAKPOINTS: u64 = 0xf;
    /// A debug register was touched while guarded.
    pub const GUARDED: u64 = 1 << 13;
    /// One instruction was run with the trap flag set.
    pub const STEP: u64 = 1 << 14;
    /// A task switch (never, in 64-bit mode).
    pub const TASK: u64 = 1 << 15;
}

/// The stack of its own a vector is handled on, or 0.
#[must_use]
pub const fn stack_of(vector: u8) -> u8 {
    match vector {
        vector::DEBUG => stack::DEBUG,
        vector::NMI => stack::NMI,
        vector::DOUBLE_FAULT => stack::DOUBLE_FAULT,
        vector::MACHINE_CHECK => stack::MACHINE_CHECK,
        _ => 0,
    }
}

const PRESENT: u64 = 1 << 47;
const NOT_SYSTEM: u64 = 1 << 44;
const EXECUTABLE: u64 = 1 << 43;
/// Readable for code, writable for data.
const USABLE: u64 = 1 << 41;
const LONG: u64 = 1 << 53;
const USER: u64 = 3 << 45;
/// A code or data segment has been loaded before.
const ACCESSED: u64 = 1 << 40;

/// The segment table of one core, whose task state segment is at
/// `tss`: nothing, kernel code, kernel data, user data, user code,
/// and the task state segment in two words. In 64-bit mode a code or
/// data segment has no base and no limit; what is left of it is
/// present, its kind, its privilege level and, for code, the 64-bit
/// flag.
#[must_use]
pub fn gdt(tss: u64) -> [u64; GDT_WORDS] {
    // Marked accessed from the start: a processor that loads a
    // segment not so marked writes the mark into this table, which
    // must then be writable wherever it is mapped (quirks register,
    // Q-31a).
    let code = PRESENT | NOT_SYSTEM | EXECUTABLE | USABLE | LONG | ACCESSED;
    let data = PRESENT | NOT_SYSTEM | USABLE | ACCESSED;
    // An available 64-bit task state segment: kind 9, its limit the
    // last byte, its base in three pieces and the word after.
    let limit = u64::from(TSS_BYTES).saturating_sub(1);
    let low = limit | (tss & 0xff_ffff) << 16 | 0x9 << 40 | PRESENT | (tss >> 24 & 0xff) << 56;
    [0, code, data, data | USER, code | USER, low, tss >> 32]
}

/// The task state segment of one core: the stack for entries from
/// user mode, the stacks of their own (index 0 is stack 1), and an
/// I/O map that begins beyond the segment, so that no port is
/// anybody's.
#[must_use]
pub fn tss(from_user: u64, own: [u64; 7]) -> [u64; TSS_WORDS] {
    let mut bytes = [0u8; TSS_WORDS * 8];
    let mut put = |at: usize, value: u64| {
        for (slot, byte) in bytes.iter_mut().skip(at).zip(value.to_le_bytes()) {
            *slot = byte;
        }
    };
    put(4, from_user);
    for (n, top) in own.into_iter().enumerate() {
        put(n.saturating_mul(8).saturating_add(36), top);
    }
    for (slot, byte) in bytes.iter_mut().skip(102).zip(TSS_BYTES.to_le_bytes()) {
        *slot = byte;
    }
    let mut words = [0u64; TSS_WORDS];
    for (word, chunk) in words.iter_mut().zip(bytes.chunks_exact(8)) {
        let mut b = [0u8; 8];
        for (to, from) in b.iter_mut().zip(chunk) {
            *to = *from;
        }
        *word = u64::from_le_bytes(b);
    }
    words
}

/// The two words of the interrupt table's entry for `vector`, whose
/// handler is at `handler`: an interrupt gate (interrupts stay off)
/// into the kernel's code segment, for privilege level 0 only, on
/// the vector's own stack if it has one.
#[must_use]
pub fn gate(vector: u8, handler: u64) -> [u64; 2] {
    let low = handler & 0xffff
        | u64::from(KERNEL_CODE) << 16
        | u64::from(stack_of(vector)) << 32
        | 0xe << 40
        | PRESENT
        | (handler >> 16 & 0xffff) << 48;
    [low, handler >> 32]
}

/// How many words the stack of [`Early`] has.
pub const EARLY_STACK_WORDS: usize = 512;

/// The tables a core has from the first lines of its boot until the
/// kernel's own are made, in one piece of memory that the boot keeps
/// for good: a segment table, a task state segment, an interrupt
/// table whose every gate leads to the same entry code as later, and
/// one small stack that every fault is taken on. A fault that early
/// is then said and stops the machine, on a stack that is whole
/// whatever became of the one that was running, where without these
/// the processor would start again without a word.
#[repr(C, align(16))]
pub struct Early {
    segments: [u64; GDT_WORDS],
    task: [u64; TSS_WORDS],
    interrupts: [[u64; 2]; VECTORS],
    stack: [u64; EARLY_STACK_WORDS],
}

const EARLY_TASK: u64 = 8 * 7;
const EARLY_INTERRUPTS: u64 = EARLY_TASK + 8 * 13;
const EARLY_STACK: u64 = EARLY_INTERRUPTS + 16 * 256;
const EARLY_TOP: u64 = EARLY_STACK + 8 * 512;
const _: () = assert!(
    GDT_WORDS == 7
        && TSS_WORDS == 13
        && VECTORS == 256
        && EARLY_STACK_WORDS == 512
        && core::mem::offset_of!(Early, task) == 56
        && core::mem::offset_of!(Early, interrupts) == 160
        && core::mem::offset_of!(Early, stack) == 4256
        && core::mem::size_of::<Early>() == 8352
        && EARLY_TOP == 8352
        && EARLY_TOP.is_multiple_of(16)
);

impl Early {
    /// The tables, not yet filled: nothing in them is present.
    #[must_use]
    pub const fn empty() -> Early {
        Early {
            segments: [0; GDT_WORDS],
            task: [0; TSS_WORDS],
            interrupts: [[0; 2]; VECTORS],
            stack: [0; EARLY_STACK_WORDS],
        }
    }

    /// Fill the tables for the place they are at, `at`, which is this
    /// value's own address as the processor will use it; `entry` says
    /// where the entry code of a vector is. Answers where the segment
    /// table and the interrupt table are, for the processor to be
    /// told, or nothing for an address they cannot be at.
    pub fn fill(&mut self, at: u64, entry: impl Fn(u8) -> u64) -> Option<(u64, u64)> {
        if !at.is_multiple_of(16) {
            return None;
        }
        let top = at.checked_add(EARLY_TOP)?;
        self.segments = gdt(at.checked_add(EARLY_TASK)?);
        // No program runs yet, so no entry comes from one; every
        // vector with a stack of its own gets the one there is. An
        // entry while another is handled writes over it, and the
        // first already stops the machine.
        self.task = tss(top, [top; 7]);
        for (vector, slot) in (0u8..=255).zip(self.interrupts.iter_mut()) {
            // Every vector on a stack of its own, the page fault of a
            // stack that ran over too: the gate's stack is the first.
            let [low, high] = gate(vector, entry(vector));
            *slot = [low & !(7 << 32) | 1 << 32, high];
        }
        Some((at, at.checked_add(EARLY_INTERRUPTS)?))
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// The segment words are the ones every 64-bit kernel loads: the
    /// values here are written out from the manuals' layout, not
    /// computed by the code under test.
    #[test]
    fn the_segments_are_64_bit_code_and_data_for_the_kernel_and_the_user() {
        let g = gdt(0);
        assert_eq!(g[0], 0);
        assert_eq!(g[1], 0x0020_9b00_0000_0000);
        assert_eq!(g[2], 0x0000_9300_0000_0000);
        assert_eq!(g[3], 0x0000_f300_0000_0000);
        assert_eq!(g[4], 0x0020_fb00_0000_0000);
        // Each selector names its entry, the user's with level 3.
        assert_eq!(usize::from(KERNEL_CODE >> 3), 1);
        assert_eq!(usize::from(KERNEL_DATA >> 3), 2);
        assert_eq!((usize::from(USER_DATA >> 3), USER_DATA & 3), (3, 3));
        assert_eq!((usize::from(USER_CODE >> 3), USER_CODE & 3), (4, 3));
        assert_eq!(usize::from(TASK >> 3), 5);
        // What `SYSCALL` assumes: the stack segment follows the code's.
        assert_eq!(KERNEL_DATA, KERNEL_CODE + 8);
        // No entry is 32-bit code: executable without the 64-bit flag.
        for word in g.iter().take(5) {
            assert!(word & EXECUTABLE == 0 || word & LONG != 0);
            // And the default-size flag is never set with it.
            assert_eq!(word & 1 << 54, 0);
        }
    }

    #[test]
    fn the_task_segment_is_described_with_its_base_in_three_places() {
        let base = 0xffff_8123_4567_89a0u64;
        let g = gdt(base);
        let (low, high) = (g[5], g[6]);
        assert_eq!(low & 0xffff, 103);
        assert_eq!(low >> 48 & 0xf, 0, "the limit's upper bits");
        let read = (low >> 16 & 0xff_ffff) | (low >> 56) << 24 | high << 32;
        assert_eq!(read, base);
        assert_eq!(low >> 40 & 0x1f, 0x9, "an available 64-bit task segment");
        assert_eq!(low >> 45 & 3, 0, "for level 0");
        assert_ne!(low & PRESENT, 0);
        assert_eq!(high >> 32, 0);
    }

    fn bytes_of(words: &[u64]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// The processor marks a task segment busy in its descriptor
    /// when the task register is loaded, and faults if it is marked
    /// already: a table has one, made unmarked, whatever its address
    /// (review list C-H4-18, 2).
    #[test]
    fn a_table_has_one_task_segment_and_it_is_not_marked_busy() {
        for tss in [0, 0xffff_8000_0012_3460, u64::MAX] {
            let table = gdt(tss);
            let system: std::vec::Vec<(usize, u64)> = table
                .iter()
                .copied()
                .enumerate()
                .filter(|(_, w)| w & PRESENT != 0 && w & NOT_SYSTEM == 0)
                .collect();
            // The word after it is the rest of its base, which may
            // look like anything.
            let first = system.first().unwrap();
            assert_eq!(first.0, 5);
            assert_eq!(first.1 >> 40 & 0xf, 0x9, "available, not busy (0xb)");
            assert!(system.iter().all(|(n, _)| *n >= 5));
        }
    }

    #[test]
    fn the_task_segment_has_the_stacks_at_their_places_and_no_ports() {
        let own = [0x1111, 0x2222, 0x3333, 0x4444, 0, 0, 0];
        let t = bytes_of(&tss(0xaaaa_bbbb_cccc_dddd, own));
        assert_eq!(t.len(), 104);
        let at = |o: usize| u64::from_le_bytes(t[o..o + 8].try_into().unwrap());
        assert_eq!(at(4), 0xaaaa_bbbb_cccc_dddd, "RSP0");
        assert_eq!((at(12), at(20)), (0, 0), "RSP1 and RSP2 are not used");
        assert_eq!(at(36), 0x1111, "IST1");
        assert_eq!(at(44), 0x2222);
        assert_eq!(at(52), 0x3333);
        assert_eq!(at(60), 0x4444);
        assert_eq!(at(84), 0, "IST7");
        // The I/O map's offset is the segment's own length: beyond
        // the limit in its descriptor, so every port is refused.
        let map = u16::from_le_bytes([t[102], t[103]]);
        assert_eq!(map, 104);
        assert!(u64::from(map) > gdt(0)[5] & 0xffff);
        assert_eq!(&t[..4], &[0; 4]);
        assert_eq!(&t[92..102], &[0; 10]);
    }

    #[test]
    fn every_gate_is_for_the_kernel_only_and_four_have_their_own_stack() {
        let handler = 0xffff_ffff_8012_3456u64;
        for v in 0..=255u8 {
            let [low, high] = gate(v, handler);
            let read = low & 0xffff | (low >> 48) << 16 | high << 32;
            assert_eq!(read, handler);
            assert_eq!(low >> 16 & 0xffff, u64::from(KERNEL_CODE));
            assert_eq!(low >> 40 & 0x1f, 0xe, "an interrupt gate");
            assert_eq!(low >> 45 & 3, 0, "vector {v} can be asked for by a user");
            assert_ne!(low & PRESENT, 0);
            assert_eq!(high >> 32, 0);
            let own = low >> 32 & 7;
            let expected = match v {
                1 => 4,
                2 => 1,
                8 => 2,
                18 => 3,
                _ => 0,
            };
            assert_eq!(own, expected, "vector {v}");
            assert_eq!(low >> 35 & 0x1f, 0);
        }
    }

    #[test]
    fn the_vectors_with_an_error_code_are_the_ten_the_manual_lists() {
        let with: Vec<u8> = (0..=255).filter(|v| has_error_code(*v)).collect();
        assert_eq!(with, [8, 10, 11, 12, 13, 14, 17, 21, 29, 30]);
    }

    /// The frame's fields are where the entry code pushes them: the
    /// last register pushed lowest, the processor's five words
    /// highest.
    #[test]
    fn the_frame_is_the_words_the_entry_code_pushes_in_order() {
        use core::mem::offset_of;
        assert_eq!(offset_of!(Frame, r15), 0);
        assert_eq!(offset_of!(Frame, rax), 14 * 8);
        assert_eq!(offset_of!(Frame, vector), 15 * 8);
        assert_eq!(offset_of!(Frame, error), 16 * 8);
        assert_eq!(offset_of!(Frame, rip), 17 * 8);
        assert_eq!(offset_of!(Frame, cs), 18 * 8);
        assert_eq!(offset_of!(Frame, rflags), 19 * 8);
        assert_eq!(offset_of!(Frame, rsp), 20 * 8);
        assert_eq!(offset_of!(Frame, ss), 21 * 8);
    }

    /// The early tables name each other by the addresses they are
    /// at, every gate leads where it is told on the one stack, and
    /// that stack ends inside the value.
    #[test]
    fn the_early_tables_are_whole_at_the_address_they_are_filled_for() {
        let at = 0xffff_ffff_3ffe_0000u64;
        let mut early = Early::empty();
        let entry = |v: u8| 0xffff_ffff_8000_1000 + u64::from(v) * 16;
        assert_eq!(early.fill(at, entry), Some((at, at + 160)));
        assert_eq!(early.segments, gdt(at + 56));
        let top = at + core::mem::size_of::<Early>() as u64;
        assert_eq!(early.task, tss(top, [top; 7]));
        assert_eq!(top % 16, 0);
        for v in 0..=255u8 {
            let [low, high] = early.interrupts[usize::from(v)];
            let handler = low & 0xffff | (low >> 48) << 16 | high << 32;
            assert_eq!(handler, entry(v), "vector {v}");
            assert_eq!(low >> 32 & 7, 1, "vector {v} is not on the stack");
            assert_eq!(low >> 16 & 0xffff, u64::from(KERNEL_CODE));
            assert_ne!(low & PRESENT, 0);
        }
        assert!(early.stack.iter().all(|w| *w == 0));
        // An address the stack would not be aligned at, or that runs
        // off the end of all addresses, is refused.
        assert_eq!(Early::empty().fill(at + 8, entry), None);
        assert_eq!(Early::empty().fill(u64::MAX - 15, entry), None);
    }
}
