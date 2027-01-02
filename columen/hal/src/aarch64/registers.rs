//! The registers of a thread that does not run, on arm64, and the one
//! way a value somebody gives becomes a register of a thread (the
//! note on arm64 §6, A64-1(a); as `x86_64::registers` for x86-64).
//!
//! Every image the kernel takes goes through [`clean`]:
//! `Thread.WriteRegisters`, the registers the first thread starts
//! with, and what a trap's dispatch or a free world hands back. The
//! state a thread returns to (`SPSR_EL1`) is made here and never
//! taken: of what is given only what a program can set for itself at
//! EL0 is kept ([`kept`]), so a thread always returns to EL0 in AArch64
//! with every interrupt unmasked and no single step pending. A cell
//! that could return with `I` set would keep its core for as long as it
//! liked.

/// The first address that is not a user's: four levels of 4 KiB
/// tables from `TTBR0_EL1` with `T0SZ = 16` end here, and with
/// `TBI0 = 0` an address with a tag is not below it (A64-4).
pub const USER_END: u64 = 1 << 48;

/// The condition flags N, Z, C and V.
pub const NZCV: u64 = 0xf << 28;
/// `PSTATE.DIT`: data-independent timing.
pub const DIT: u64 = 1 << 24;
/// `PSTATE.TCO`: tag checks overridden.
pub const TCO: u64 = 1 << 25;
/// `PSTATE.SSBS`: speculative store bypass safe.
pub const SSBS: u64 = 1 << 12;
/// `PSTATE.BTYPE`: the branch type that stands while an indirect branch
/// lands, which an interrupt there saves.
pub const BTYPE: u64 = 0b11 << 10;
/// The state every thread returns with but for [`kept`]: `M = 0`
/// (EL0t), `nRW = 0` (AArch64), `D = A = I = F = 0`, `SS = 0`,
/// `IL = 0`, no `PAN`, nothing else carried in from outside.
pub const STATE_SET: u64 = 0;

/// What the processor has of the state a program sets at EL0 itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Features {
    /// `FEAT_DIT`.
    pub dit: bool,
    /// `FEAT_SSBS`.
    pub ssbs: bool,
    /// `FEAT_MTE` (with it, `TCO`).
    pub mte: bool,
    /// `FEAT_BTI` (with it, `BTYPE`).
    pub bti: bool,
}

impl Features {
    /// From `ID_AA64PFR0_EL1` (`DIT`, bits 51:48) and `ID_AA64PFR1_EL1`
    /// (`BT`, 3:0; `SSBS`, 7:4; `MTE`, 11:8).
    #[must_use]
    pub const fn from_ids(pfr0: u64, pfr1: u64) -> Features {
        Features {
            dit: (pfr0 >> 48) & 0xf != 0,
            ssbs: (pfr1 >> 4) & 0xf != 0,
            mte: (pfr1 >> 8) & 0xf != 0,
            bti: pfr1 & 0xf != 0,
        }
    }
}

/// The bits of a saved state a program may have as it likes, because
/// it can set them at EL0 itself (the kernel's thread, 2026-12-31): the
/// condition flags, and `DIT`, `SSBS`, `TCO` and `BTYPE` each where the
/// processor has it. Cleared, a program that turned `DIT` on for its keys
/// would lose it at the next interrupt; refused, any program that wrote
/// `DIT` or was interrupted as a branch landed would stop the machine.
#[must_use]
pub const fn kept(features: Features) -> u64 {
    let mut bits = NZCV;
    if features.dit {
        bits |= DIT;
    }
    if features.ssbs {
        bits |= SSBS;
    }
    if features.mte {
        bits |= TCO;
    }
    if features.bti {
        bits |= BTYPE;
    }
    bits
}

/// The state a new thread starts with: `DIT` on where there is one, as
/// Columen on x86-64 has even timing on for every program.
#[must_use]
pub const fn first_state(features: Features) -> u64 {
    if features.dit {
        DIT
    } else {
        STATE_SET
    }
}

/// The words of a thread's saved registers: `x0` to `x30`, the stack
/// pointer (`SP_EL0`), where it runs next (`ELR_EL1`), the saved
/// state (`SPSR_EL1`) and the thread's pointer (`TPIDR_EL0`). Agreed
/// with the kernel's thread: 35, without `TPIDRRO_EL0`, in
/// `columen_abi::aarch64`'s order.
pub const WORDS: usize = 35;
const _: () = {
    use columen_abi::aarch64::{
        INSTRUCTION_WORD, REGISTER_IMAGE, STACK_WORD, STATE_WORD, THREAD_WORD,
    };
    assert!(REGISTER_IMAGE == 35 && WORDS == 35);
    assert!(core::mem::offset_of!(Registers, general) == 0);
    assert!(core::mem::offset_of!(Registers, stack) == STACK_WORD * 8);
    assert!(core::mem::offset_of!(Registers, instruction) == INSTRUCTION_WORD * 8);
    assert!(core::mem::offset_of!(Registers, state) == STATE_WORD * 8);
    assert!(core::mem::offset_of!(Registers, thread) == THREAD_WORD * 8);
};

/// A thread's registers, laid out as the entry code saves them and as
/// the image of `Thread.ReadRegisters` has them.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Registers {
    /// `x0` to `x30`.
    pub general: [u64; 31],
    /// `SP_EL0`.
    pub stack: u64,
    /// Where it runs next (`ELR_EL1`).
    pub instruction: u64,
    /// The state it returns with (`SPSR_EL1`).
    pub state: u64,
    /// `TPIDR_EL0`: a program's own pointer to what is its thread's.
    pub thread: u64,
}

impl Registers {
    /// From the words of the register image, in its order.
    #[must_use]
    pub const fn from_words(words: &[u64; WORDS]) -> Registers {
        let [general @ .., stack, instruction, state, thread] = *words;
        Registers {
            general,
            stack,
            instruction,
            state,
            thread,
        }
    }

    /// The words of the register image, in its order.
    #[must_use]
    pub const fn words(&self) -> [u64; WORDS] {
        let mut words = [0; WORDS];
        let [general @ .., stack, instruction, state, thread] = &mut words;
        *general = self.general;
        *stack = self.stack;
        *instruction = self.instruction;
        *state = self.state;
        *thread = self.thread;
        words
    }
}

/// A value that cannot be a thread's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// Where it runs next is not a user address.
    Instruction(u64),
    /// The stack pointer is not a user address.
    Stack(u64),
}

/// Registers [`clean`] made: the only ones a thread is sent to EL0 with
/// (`columen_arch_aarch64::Core::to_el0`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Clean(Registers);

impl Clean {
    /// The registers.
    #[must_use]
    pub const fn registers(&self) -> &Registers {
        &self.0
    }
}

/// What of the given registers a thread may have: the same, with the
/// state cut down to [`kept`] and [`STATE_SET`] added. The
/// thread's pointer is the program's and may hold anything: the
/// kernel never reads through it.
///
/// Only for registers somebody *gives* a thread (`WriteRegisters`, the
/// trap's dispatch, the first thread), never for what an entry saved
/// (the kernel's thread, 2026-12-31): a program may set its own stack
/// pointer to anything and jump above [`USER_END`], so that `ELR_EL1`
/// holds that address. At EL0 either only faults, to the program; were
/// saving or leaving to refuse it, any program could stop the machine
/// (C-FW-2 on x86-64). What an entry saved goes back with its state cut
/// the same way, and its addresses as they were.
///
/// # Errors
/// The first address that is not a user's, at or above [`USER_END`]:
/// one given from outside, which the kernel will not hand on.
pub fn clean(given: &Registers, features: Features) -> Result<Clean, Refused> {
    if given.instruction >= USER_END {
        return Err(Refused::Instruction(given.instruction));
    }
    if given.stack >= USER_END {
        return Err(Refused::Stack(given.stack));
    }
    Ok(Clean(Registers {
        state: given.state & kept(features) | STATE_SET,
        ..*given
    }))
}

/// The registers an entry saved, to go back to EL0 with: the state cut
/// as [`clean`] cuts it, and the addresses as they were, never refused
/// (the kernel's thread, 2026-12-31). A program may set its own stack
/// pointer to anything and jump above [`USER_END`]; at EL0 either only
/// faults, to the program, where refusing it on the way out would let
/// any program stop the machine (C-FW-2 on x86-64).
#[must_use]
pub const fn resume(saved: &Registers, features: Features) -> Clean {
    let mut r = *saved;
    r.state = saved.state & kept(features) | STATE_SET;
    Clean(r)
}

/// Whether a saved state is one [`clean`] could have made: what the
/// image's check and the exit path's assertion ask (A64-1(c)).
#[must_use]
pub const fn returns_to_el0(state: u64, features: Features) -> bool {
    state & !kept(features) == STATE_SET
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;

    const NONE: Features = Features {
        dit: false,
        ssbs: false,
        mte: false,
        bti: false,
    };
    const ALL: Features = Features {
        dit: true,
        ssbs: true,
        mte: true,
        bti: true,
    };

    #[test]
    fn every_bit_but_the_flags_is_made_by_the_kernel() {
        for bit in 0..64 {
            let given = Registers {
                state: 1 << bit,
                ..Registers::default()
            };
            let left = clean(&given, NONE).unwrap().registers().state;
            assert_eq!(left != 0, (28..32).contains(&bit), "bit {bit}");
            assert!(returns_to_el0(left, NONE));
        }
    }

    #[test]
    fn what_a_program_sets_itself_is_kept_where_there_is_one() {
        for bit in 0..64 {
            let given = Registers {
                state: 1 << bit,
                ..Registers::default()
            };
            let left = clean(&given, ALL).unwrap().registers().state;
            let own = (28..32).contains(&bit) || [24, 25, 12, 11, 10].contains(&bit);
            assert_eq!(left != 0, own, "bit {bit}");
            assert!(returns_to_el0(left, ALL));
        }
        // DIT set by a program, saved by an interrupt: the exit's check
        // holds where the processor has DIT, and not where it has none.
        assert!(returns_to_el0(DIT | BTYPE, ALL));
        assert!(!returns_to_el0(DIT, NONE));
    }

    #[test]
    fn features_are_read_from_the_id_registers() {
        // What Vaahana's HVF guest reports.
        let f = Features::from_ids(0x1101_0000_1111_0011, 0x2_0200_0001);
        assert_eq!(
            f,
            Features {
                dit: true,
                ssbs: false,
                mte: false,
                bti: true,
            }
        );
        assert_eq!(first_state(f), DIT);
        assert_eq!(first_state(NONE), 0);
    }

    #[test]
    fn a_thread_cannot_mask_interrupts_or_leave_el0() {
        // D, A, I and F, EL1h, AArch32 and a pending step: all gone.
        let given = Registers {
            state: 0xf << 6 | 0x5 | 1 << 4 | 1 << 21 | 1 << 20,
            ..Registers::default()
        };
        assert_eq!(clean(&given, ALL).unwrap().registers().state, 0);
        assert!(!returns_to_el0(0x3c5, ALL));
    }

    #[test]
    fn kernel_addresses_are_refused() {
        let at = |instruction, stack| Registers {
            instruction,
            stack,
            ..Registers::default()
        };
        assert_eq!(
            clean(&at(USER_END, 0), ALL),
            Err(Refused::Instruction(USER_END))
        );
        assert_eq!(clean(&at(0, u64::MAX), ALL), Err(Refused::Stack(u64::MAX)));
        // A tagged address is not a user's: TBI0 is off.
        assert!(clean(&at(0x0100_0000_0000_1000, 0), ALL).is_err());
        assert!(clean(&at(USER_END - 4, USER_END - 16), ALL).is_ok());
    }

    #[test]
    fn the_words_go_in_the_abis_order() {
        let mut words = [0u64; WORDS];
        for (i, w) in words.iter_mut().enumerate() {
            *w = u64::try_from(i).unwrap() + 100;
        }
        let r = Registers::from_words(&words);
        assert_eq!(r.general[30], 130);
        assert_eq!(r.stack, 131);
        assert_eq!(r.instruction, 132);
        assert_eq!(r.state, 133);
        assert_eq!(r.thread, 134);
        assert_eq!(r.words(), words);
    }

    #[test]
    fn what_was_saved_goes_back_whatever_its_addresses() {
        let saved = Registers {
            instruction: u64::MAX - 3,
            stack: USER_END + 16,
            state: 0x3c5 | NZCV | DIT,
            ..Registers::default()
        };
        let back = resume(&saved, ALL);
        assert_eq!(back.registers().instruction, u64::MAX - 3);
        assert_eq!(back.registers().stack, USER_END + 16);
        assert_eq!(back.registers().state, NZCV | DIT);
        assert!(returns_to_el0(back.registers().state, ALL));
        assert!(clean(&saved, ALL).is_err());
    }

    #[test]
    fn the_words_are_the_fields() {
        assert_eq!(WORDS, core::mem::size_of::<Registers>() / 8);
    }
}
