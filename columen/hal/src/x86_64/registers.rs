//! The registers of a thread that does not run, on x86-64, and the
//! one way a value somebody gives becomes a register of a thread
//! (hardware layer design §5b, H3-5; review finding C-H-2).
//!
//! `Thread.WriteRegisters` and the registers the first thread starts
//! with both go through [`clean`]. Nothing given is taken as it is:
//! the instruction and stack pointers must be user addresses, of the
//! flags only those a program may set itself are kept, the bases of
//! FS and GS must be user addresses, and there is no field for a
//! segment selector, a debug register or anything of the kernel's.
//! The floating-point and vector registers are not here: their area
//! is the kernel's own format (`extended`), and nobody writes it but
//! the processor.

use crate::x86_64::descriptors::{flag, Frame, USER_CODE, USER_DATA};
use columen_core::{Fault, Header, Mem, Phys, THREAD_EXTENDED, THREAD_REGISTERS};

/// The first address that is not a user's: the lower half of four
/// levels of page tables ends here.
pub const USER_END: u64 = 1 << 47;

/// The flags a program may have as it likes: carry, parity, adjust,
/// zero, sign, direction, overflow.
pub const FLAGS_KEPT: u64 = 1 << 0 | 1 << 2 | 1 << 4 | 1 << 6 | 1 << 7 | 1 << 10 | 1 << 11;
/// The flags every thread runs with: the bit that is always one, and
/// interrupts on.
pub const FLAGS_SET: u64 = 1 << 1 | 1 << 9;

/// The number of the stack pointer among the general registers.
pub const STACK: usize = 4;
/// The words of a thread's saved registers: the sixteen general
/// registers by their number in an instruction's encoding
/// (`columen_abi::x86_64::Register`), then the instruction pointer,
/// the flags, and the bases of FS and GS.
pub const WORDS: u64 = 20;
const _: () = assert!(THREAD_REGISTERS + WORDS * 8 <= THREAD_EXTENDED);

/// A thread's registers.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Registers {
    /// The general registers, by number.
    pub general: [u64; 16],
    /// Where it runs next.
    pub instruction: u64,
    /// The flags.
    pub flags: u64,
    /// The base of FS: a program's own pointer to what is its
    /// thread's.
    pub fs_base: u64,
    /// The base of GS, likewise.
    pub gs_base: u64,
}

/// A value that cannot be a thread's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// The instruction pointer is not a user address.
    Instruction(u64),
    /// The stack pointer is not a user address.
    Stack(u64),
    /// The base of FS is not a user address.
    FsBase(u64),
    /// The base of GS is not a user address.
    GsBase(u64),
}

/// What of the given registers a thread may have: the same, with the
/// flags cut down to [`FLAGS_KEPT`] and [`FLAGS_SET`] added.
///
/// # Errors
/// The first address that is not a user's. An address at or above
/// [`USER_END`] is refused whether or not it is canonical: the
/// processor faults in the kernel when it is given one that is not,
/// and one that is would be the kernel's.
pub fn clean(given: &Registers) -> Result<Registers, Refused> {
    let user = |address: u64| address < USER_END;
    if !user(given.instruction) {
        return Err(Refused::Instruction(given.instruction));
    }
    let stack = given.general.get(STACK).copied().unwrap_or(u64::MAX);
    if !user(stack) {
        return Err(Refused::Stack(stack));
    }
    if !user(given.fs_base) {
        return Err(Refused::FsBase(given.fs_base));
    }
    if !user(given.gs_base) {
        return Err(Refused::GsBase(given.gs_base));
    }
    Ok(Registers {
        flags: given.flags & FLAGS_KEPT | FLAGS_SET,
        ..*given
    })
}

/// Where a thread's saved registers are.
///
/// # Errors
/// The thread does not read as an object.
pub fn area<M: Mem>(mem: &M, thread: Header) -> Result<Phys, Fault> {
    let body = thread.body(mem)?;
    let at = body.raw().saturating_add(THREAD_REGISTERS);
    Phys::new(at).ok_or(Fault::BadAddress(at))
}

/// The registers as the words a thread's area keeps: the general
/// ones by number, then where it runs next, the flags and the two
/// bases.
#[must_use]
pub fn words(r: &Registers) -> [u64; 20] {
    let mut words = [0u64; 20];
    for (to, from) in words.iter_mut().zip(r.general.iter().chain([
        &r.instruction,
        &r.flags,
        &r.fs_base,
        &r.gs_base,
    ])) {
        *to = *from;
    }
    words
}

/// Give a thread that does not run these registers, if they can be
/// a thread's: the area at `area` gets [`clean`]'s answer, or is not
/// touched.
///
/// # Errors
/// Memory that could not be written, as the outer error; the value
/// refused, as the inner one.
pub fn write<M: Mem>(
    mem: &mut M,
    area: Phys,
    given: &Registers,
) -> Result<Result<(), Refused>, Fault> {
    let cleaned = match clean(given) {
        Ok(cleaned) => cleaned,
        Err(refused) => return Ok(Err(refused)),
    };
    for (i, word) in (0u64..).zip(words(&cleaned)) {
        mem.store(area.word(i).ok_or(Fault::BadAddress(area.raw()))?, word)?;
    }
    Ok(Ok(()))
}

/// The registers these words are, in the order of [`words`], if they
/// are as many as that.
#[must_use]
pub fn from_words(words: &[u64]) -> Option<Registers> {
    let (general, rest) = words.split_at_checked(16)?;
    let [instruction, flags, fs_base, gs_base] = rest else {
        return None;
    };
    Some(Registers {
        general: general.try_into().ok()?,
        instruction: *instruction,
        flags: *flags,
        fs_base: *fs_base,
        gs_base: *gs_base,
    })
}

/// The registers saved at `area`.
///
/// # Errors
/// Memory that could not be read.
pub fn read<M: Mem>(mem: &M, area: Phys) -> Result<Registers, Fault> {
    let mut words = [0u64; 20];
    for (i, word) in (0u64..).zip(words.iter_mut()) {
        *word = mem.load(area.word(i).ok_or(Fault::BadAddress(area.raw()))?)?;
    }
    from_words(&words).ok_or(Fault::BadAddress(area.raw()))
}

/// The flags a thread that ran may come back with: its own
/// ([`FLAGS_KEPT`]), and those a program can set with `POPF` and
/// that harm nobody but itself: trap, nested task, resume, alignment
/// check, identification. Never the I/O privilege level, virtual
/// 8086 mode or the virtual interrupt pair.
pub const FLAGS_RETURNED: u64 = FLAGS_KEPT
    | flag::TRAP
    | flag::NESTED_TASK
    | flag::RESUME
    | flag::ALIGNMENT_CHECK
    | flag::IDENTIFICATION;

/// A thread's registers as the entry code saved them, and the two
/// bases as the processor had them. Nothing is checked: they are
/// what the thread itself made them, and a program may give its
/// bases any address the processor takes, the kernel's too (review
/// of step H3 (b)). They are checked when they are loaded again
/// ([`leave`]).
#[must_use]
pub fn taken(frame: &Frame, fs_base: u64, gs_base: u64) -> Registers {
    Registers {
        general: [
            frame.rax, frame.rcx, frame.rdx, frame.rbx, frame.rsp, frame.rbp, frame.rsi, frame.rdi,
            frame.r8, frame.r9, frame.r10, frame.r11, frame.r12, frame.r13, frame.r14, frame.r15,
        ],
        instruction: frame.rip,
        flags: frame.rflags,
        fs_base,
        gs_base,
    }
}

/// Whether the processor takes this address as one: bits 47 to 63
/// all alike.
#[must_use]
pub const fn canonical(address: u64) -> bool {
    let top = address >> 47;
    top == 0 || top == 0x1_ffff
}

/// The first address of the kernel's half: the processor takes it as
/// an instruction pointer, and no program can run there. No entry of
/// that half is a program's (`paging::check_half`, on the tables the
/// machine runs on), and none of a program's tables reaches it. With
/// five levels of tables the half would begin elsewhere: a machine
/// handed over so is refused (`features::control::LEVELS_5`).
pub const NOWHERE: u64 = 0xffff_8000_0000_0000;
const _: () = assert!(NOWHERE >= USER_END && canonical(NOWHERE));

/// What the entry code restores so that this thread runs: every
/// word of the frame, whatever it held. The segments are the user's
/// two and no others; the flags are [`FLAGS_RETURNED`] of the saved
/// ones with interrupts on; the stack pointer is as saved (a program
/// can load any value into it itself).
///
/// The instruction pointer is as saved too, if the processor takes
/// it. A program that jumped to an address of the kernel's faulted
/// with that address as its next instruction, and if it is let go on
/// it makes the same fault there again: the page is not the user's.
/// An address the processor does not take can be saved as well
/// (`SYSCALL` at the last bytes of the user's half does it), and
/// `IRETQ` to one would fault in the kernel. In its place comes
/// [`NOWHERE`], where the program faults as it would have. So no
/// program's next instruction keeps a core in the kernel (review
/// finding C-FW-2). Every way out goes through here, and the one
/// instruction it ends with is `IRETQ`: with `SYSRET` such an address
/// would fault in the kernel on Intel processors, on the program's
/// stack (`scripts/columen-image.sh` finds none in the image).
///
/// # Errors
/// A base the processor does not take, which no saved base is: the
/// instruction that loads it would fault in the kernel.
pub fn leave(r: &Registers) -> Result<Frame, Refused> {
    let instruction = if canonical(r.instruction) {
        r.instruction
    } else {
        NOWHERE
    };
    if !canonical(r.fs_base) {
        return Err(Refused::FsBase(r.fs_base));
    }
    if !canonical(r.gs_base) {
        return Err(Refused::GsBase(r.gs_base));
    }
    let [rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi, r8, r9, r10, r11, r12, r13, r14, r15] = r.general;
    Ok(Frame {
        r15,
        r14,
        r13,
        r12,
        r11,
        r10,
        r9,
        r8,
        rbp,
        rdi,
        rsi,
        rdx,
        rcx,
        rbx,
        rax,
        vector: 0,
        error: 0,
        rip: instruction,
        cs: u64::from(USER_CODE),
        rflags: r.flags & FLAGS_RETURNED | FLAGS_SET,
        rsp,
        ss: u64::from(USER_DATA),
    })
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
mod tests {
    use super::*;
    use columen_core::ArrayMem;

    fn some() -> Registers {
        let mut general = [0u64; 16];
        for (i, g) in general.iter_mut().enumerate() {
            // Anything at all may be in a general register, a
            // kernel address too.
            *g = 0xffff_8000_0000_0000 + i as u64;
        }
        general[STACK] = 0x7000_1000;
        Registers {
            general,
            instruction: 0x40_1000,
            flags: 0x246,
            fs_base: 0x7fff_0000_0000,
            gs_base: 0,
        }
    }

    /// Of the flags a caller gives, only the seven a program can set
    /// itself stay; every thread has interrupts on. Each bit of the
    /// register, one at a time and all together.
    #[test]
    fn of_the_flags_only_a_programs_own_are_kept_and_interrupts_are_on() {
        for bit in 0..64 {
            let mut r = some();
            r.flags = 1 << bit;
            let flags = clean(&r).unwrap().flags;
            let kept = matches!(bit, 0 | 2 | 4 | 6 | 7 | 10 | 11);
            assert_eq!(flags, 0x202 | if kept { 1 << bit } else { 0 }, "bit {bit}");
        }
        let mut r = some();
        r.flags = u64::MAX;
        // Not: trap (8), I/O privilege (12, 13), nested task (14),
        // resume (16), virtual 8086 (17), alignment check (18), the
        // virtual interrupt pair (19, 20), identification (21).
        assert_eq!(clean(&r).unwrap().flags, 0xed7);
        r.flags = 0;
        assert_eq!(clean(&r).unwrap().flags, 0x202);
    }

    /// The four addresses must be a user's; everything else is kept
    /// as given.
    #[test]
    fn the_pointers_and_bases_must_be_user_addresses() {
        assert_eq!(
            clean(&some()),
            Ok(Registers {
                flags: 0x246,
                ..some()
            })
        );
        type Set = fn(&mut Registers, u64);
        type Names = fn(u64) -> Refused;
        let fields: [(Set, Names); 4] = [
            (|r, v| r.instruction = v, Refused::Instruction),
            (|r, v| r.general[STACK] = v, Refused::Stack),
            (|r, v| r.fs_base = v, Refused::FsBase),
            (|r, v| r.gs_base = v, Refused::GsBase),
        ];
        for (set, refused) in fields {
            for good in [0, 1, 0x1000, USER_END - 1, 0x0000_7fff_ffff_ffff] {
                let mut r = some();
                set(&mut r, good);
                assert!(clean(&r).is_ok(), "{good:x}");
            }
            for bad in [
                USER_END,
                0x0000_8000_0000_0000,
                USER_END + 0x1000,
                // Not canonical: a fault in the kernel if loaded.
                0x0001_0000_0000_0000,
                0x8000_0000_0000_0000,
                // The kernel's.
                0xffff_8000_0000_0000,
                0xffff_ffff_8000_0000,
                u64::MAX,
            ] {
                let mut r = some();
                set(&mut r, bad);
                assert_eq!(clean(&r), Err(refused(bad)), "{bad:x}");
            }
        }
        // The first that is wrong is the one named.
        let mut r = some();
        r.instruction = u64::MAX;
        r.fs_base = u64::MAX;
        assert_eq!(clean(&r), Err(Refused::Instruction(u64::MAX)));
    }

    /// What is written is what was cleaned, word for word where the
    /// layout says, and a refused value writes nothing at all.
    #[test]
    fn a_thread_gets_the_cleaned_registers_or_nothing() {
        const FILL: u64 = 0x5555_5555_5555_5555;
        let base = Phys::new(0x1_0000).unwrap();
        let mut mem = ArrayMem::<64>::new(base, FILL);
        let area = base.word(8).unwrap();
        let mut given = some();
        given.flags = u64::MAX;
        assert_eq!(write(&mut mem, area, &given), Ok(Ok(())));
        let word = |mem: &ArrayMem<64>, i: u64| mem.load(base.word(i).unwrap()).unwrap();
        for i in 0..16 {
            assert_eq!(word(&mem, 8 + i), given.general[i as usize]);
        }
        assert_eq!(word(&mem, 8 + 4), 0x7000_1000);
        assert_eq!(word(&mem, 8 + 16), 0x40_1000);
        assert_eq!(word(&mem, 8 + 17), 0xed7);
        assert_eq!(word(&mem, 8 + 18), 0x7fff_0000_0000);
        assert_eq!(word(&mem, 8 + 19), 0);
        // Nothing before or after.
        assert_eq!((word(&mem, 7), word(&mem, 8 + 20)), (FILL, FILL));
        assert_eq!(
            read(&mem, area),
            Ok(Registers {
                flags: 0xed7,
                ..given
            })
        );

        let before = mem.clone();
        let mut bad = some();
        bad.general[STACK] = USER_END;
        assert_eq!(
            write(&mut mem, area, &bad),
            Ok(Err(Refused::Stack(USER_END)))
        );
        assert_eq!(mem, before);
        // Memory that is not there is the caller's fault to hear of.
        let beyond = base.word(60).unwrap();
        assert!(write(&mut mem, beyond, &some()).is_err());
        assert!(read(&mem, beyond).is_err());
    }

    /// What the entry code saved becomes the thread's registers word
    /// for word, and what is restored is those again, but for what a
    /// program must not choose.
    #[test]
    fn a_frame_becomes_registers_and_registers_a_frame() {
        let mut frame = Frame::default();
        let names: [fn(&mut Frame) -> &mut u64; 16] = [
            |f| &mut f.rax,
            |f| &mut f.rcx,
            |f| &mut f.rdx,
            |f| &mut f.rbx,
            |f| &mut f.rsp,
            |f| &mut f.rbp,
            |f| &mut f.rsi,
            |f| &mut f.rdi,
            |f| &mut f.r8,
            |f| &mut f.r9,
            |f| &mut f.r10,
            |f| &mut f.r11,
            |f| &mut f.r12,
            |f| &mut f.r13,
            |f| &mut f.r14,
            |f| &mut f.r15,
        ];
        for (i, name) in names.iter().enumerate() {
            *name(&mut frame) = 0xffff_9000_0000_0000 + i as u64;
        }
        frame.rip = 0x40_1002;
        frame.rflags = 0x246;
        frame.cs = 0x1234;
        frame.ss = 0x5678;
        frame.vector = 256;
        frame.error = 9;
        let r = taken(&frame, 0xffff_8000_0000_0000, 0x7000);
        for (i, word) in r.general.iter().enumerate() {
            assert_eq!(*word, 0xffff_9000_0000_0000 + i as u64);
        }
        assert_eq!((r.instruction, r.flags), (0x40_1002, 0x246));
        assert_eq!((r.fs_base, r.gs_base), (0xffff_8000_0000_0000, 0x7000));
        let back = leave(&r).unwrap();
        // The segments are constants, never what was saved; vector
        // and error are nothing.
        assert_eq!((back.cs, back.ss), (0x23, 0x1b));
        assert_eq!((back.vector, back.error), (0, 0));
        assert_eq!(
            back,
            Frame {
                cs: 0x23,
                ss: 0x1b,
                vector: 0,
                error: 0,
                ..frame
            }
        );
    }

    /// The flags on the way out, bit by bit: a program's own, the
    /// five it can set for itself, interrupts always on, and never
    /// the I/O privilege level, virtual 8086 mode or the virtual
    /// interrupt pair.
    #[test]
    fn the_flags_on_the_way_out_are_never_the_kernels_to_lose() {
        for bit in 0..64 {
            let mut r = some();
            r.flags = 1 << bit;
            let flags = leave(&r).unwrap().rflags;
            let kept = matches!(bit, 0 | 2 | 4 | 6 | 7 | 8 | 10 | 11 | 14 | 16 | 18 | 21);
            assert_eq!(flags, 0x202 | if kept { 1 << bit } else { 0 }, "bit {bit}");
        }
        let mut r = some();
        r.flags = u64::MAX;
        assert_eq!(leave(&r).unwrap().rflags, 0x25_4fd7);
        // The way out from ring 0 takes the I/O privilege level from
        // the frame: whatever was saved or given, it is 0 there, and
        // so are virtual 8086 mode and the virtual interrupt pair.
        r.flags = 3 << 12 | 1 << 17 | 1 << 19 | 1 << 20;
        assert_eq!(leave(&r).unwrap().rflags, 0x202);
    }

    /// The way out never has what would fault in the kernel, and lets
    /// through what a program can do to itself.
    #[test]
    fn the_way_out_never_has_what_the_processor_would_fault_on_in_the_kernel() {
        // Wherever the program jumped to, it goes on there and
        // faults, if the processor takes the address.
        for same in [0, USER_END - 1, NOWHERE, 0xffff_ffff_8000_0000, u64::MAX] {
            let mut r = some();
            r.instruction = same;
            assert_eq!(leave(&r).unwrap().rip, same, "{same:x}");
        }
        // One it does not take is never in the frame.
        for bad in [
            USER_END,
            0x0001_0000_0000_0000,
            0xfffe_8000_0000_0000,
            NOWHERE - 1,
        ] {
            let mut r = some();
            r.instruction = bad;
            assert_eq!(leave(&r).unwrap().rip, NOWHERE, "{bad:x}");
        }
        // Any stack pointer: a program can load one itself.
        for any in [0, USER_END, 0x1234_0000_0000_0000, u64::MAX] {
            let mut r = some();
            r.general[STACK] = any;
            assert_eq!(leave(&r).unwrap().rsp, any);
        }
        // A base may be the kernel's address (a program can set
        // that itself), but not one the processor does not take.
        for good in [0, USER_END - 1, 0xffff_8000_0000_0000, u64::MAX] {
            let mut r = some();
            r.fs_base = good;
            r.gs_base = good;
            assert!(leave(&r).is_ok(), "{good:x}");
            assert!(canonical(good));
        }
        for bad in [
            USER_END,
            0x0001_0000_0000_0000,
            0xfffe_8000_0000_0000,
            0xffff_7fff_ffff_ffff,
        ] {
            assert!(!canonical(bad));
            let mut r = some();
            r.fs_base = bad;
            assert_eq!(leave(&r), Err(Refused::FsBase(bad)));
            let mut r = some();
            r.gs_base = bad;
            assert_eq!(leave(&r), Err(Refused::GsBase(bad)));
        }
    }
}
