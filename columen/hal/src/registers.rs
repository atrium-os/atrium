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

fn words(r: &Registers) -> [u64; 20] {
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

/// The registers saved at `area`.
///
/// # Errors
/// Memory that could not be read.
pub fn read<M: Mem>(mem: &M, area: Phys) -> Result<Registers, Fault> {
    let mut words = [0u64; 20];
    for (i, word) in (0u64..).zip(words.iter_mut()) {
        *word = mem.load(area.word(i).ok_or(Fault::BadAddress(area.raw()))?)?;
    }
    let mut r = Registers::default();
    let (general, rest) = words.split_at(16);
    for (to, from) in r.general.iter_mut().zip(general) {
        *to = *from;
    }
    if let [instruction, flags, fs_base, gs_base] = rest {
        r.instruction = *instruction;
        r.flags = *flags;
        r.fs_base = *fs_base;
        r.gs_base = *gs_base;
    }
    Ok(r)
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
}
