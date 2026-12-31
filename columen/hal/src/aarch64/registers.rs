//! The registers of a thread that does not run, on arm64, and the one
//! way a value somebody gives becomes a register of a thread (the
//! note on arm64 §6, A64-1(a); as `x86_64::registers` for x86-64).
//!
//! Every image the kernel takes goes through [`clean`]:
//! `Thread.WriteRegisters`, the registers the first thread starts
//! with, and what a trap's dispatch or a free world hands back. The
//! state a thread returns to (`SPSR_EL1`) is made here and never
//! taken: of what is given only the four condition flags are kept, so
//! a thread always returns to EL0 in AArch64 with every interrupt
//! unmasked and no single step pending. A cell that could return with
//! `I` set would keep its core for as long as it liked.

/// The first address that is not a user's: four levels of 4 KiB
/// tables from `TTBR0_EL1` with `T0SZ = 16` end here, and with
/// `TBI0 = 0` an address with a tag is not below it (A64-4).
pub const USER_END: u64 = 1 << 48;

/// The bits of the saved state a program may have as it likes: the
/// condition flags N, Z, C and V.
pub const STATE_KEPT: u64 = 0xf << 28;
/// The state every thread returns with: none of the rest. `M = 0`
/// (EL0t), `nRW = 0` (AArch64), `D = A = I = F = 0`, `SS = 0`,
/// `IL = 0`, no branch type pending, no `PAN`, `DIT`, `SSBS` or `TCO`
/// carried in from outside.
pub const STATE_SET: u64 = 0;

/// The words of a thread's saved registers: `x0` to `x30`, the stack
/// pointer (`SP_EL0`), where it runs next (`ELR_EL1`), the saved
/// state (`SPSR_EL1`) and the thread's pointer (`TPIDR_EL0`). Agreed
/// with the kernel's thread: 35, without `TPIDRRO_EL0`.
pub const WORDS: u64 = 35;

/// A thread's registers.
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

/// A value that cannot be a thread's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// Where it runs next is not a user address.
    Instruction(u64),
    /// The stack pointer is not a user address.
    Stack(u64),
}

/// What of the given registers a thread may have: the same, with the
/// state cut down to [`STATE_KEPT`] and [`STATE_SET`] added. The
/// thread's pointer is the program's and may hold anything: the
/// kernel never reads through it.
///
/// # Errors
/// The first address that is not a user's: an address at or above
/// [`USER_END`] would fault at EL1 on the way out or be the kernel's.
pub fn clean(given: &Registers) -> Result<Registers, Refused> {
    if given.instruction >= USER_END {
        return Err(Refused::Instruction(given.instruction));
    }
    if given.stack >= USER_END {
        return Err(Refused::Stack(given.stack));
    }
    Ok(Registers {
        state: given.state & STATE_KEPT | STATE_SET,
        ..*given
    })
}

/// Whether a saved state is one [`clean`] could have made: what the
/// image's check and the exit path's assertion ask (A64-1(c)).
#[must_use]
pub const fn returns_to_el0(state: u64) -> bool {
    state & !STATE_KEPT == STATE_SET
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_bit_but_the_flags_is_made_by_the_kernel() {
        for bit in 0..64 {
            let given = Registers {
                state: 1 << bit,
                ..Registers::default()
            };
            let kept = clean(&given).unwrap().state;
            assert_eq!(kept != 0, (28..32).contains(&bit), "bit {bit}");
            assert!(returns_to_el0(kept));
        }
    }

    #[test]
    fn a_thread_cannot_mask_interrupts_or_leave_el0() {
        // D, A, I and F, EL1h, AArch32 and a pending step: all gone.
        let given = Registers {
            state: 0xf << 6 | 0x5 | 1 << 4 | 1 << 21 | 1 << 20,
            ..Registers::default()
        };
        assert_eq!(clean(&given).unwrap().state, 0);
        assert!(!returns_to_el0(0x3c5));
    }

    #[test]
    fn kernel_addresses_are_refused() {
        let at = |instruction, stack| Registers {
            instruction,
            stack,
            ..Registers::default()
        };
        assert_eq!(clean(&at(USER_END, 0)), Err(Refused::Instruction(USER_END)));
        assert_eq!(clean(&at(0, u64::MAX)), Err(Refused::Stack(u64::MAX)));
        // A tagged address is not a user's: TBI0 is off.
        assert!(clean(&at(0x0100_0000_0000_1000, 0)).is_err());
        assert!(clean(&at(USER_END - 4, USER_END - 16)).is_ok());
    }

    #[test]
    fn the_words_are_the_fields() {
        assert_eq!(
            WORDS,
            u64::try_from(core::mem::size_of::<Registers>() / 8).unwrap()
        );
    }
}
