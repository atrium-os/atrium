//! What an entry from EL0 is (the note on arm64 §7, step 4; the
//! kernel spec §5.2 for the trap page): a trap, made by the one `SVC`
//! in the trap page, or a fault, with the words `columen_abi` gives a
//! fault on arm64. An `SVC` anywhere else is a fault to the program
//! and never a call (as on x86-64, the kernel's thread, 2026-12-31).

use super::registers::USER_END;
use columen_abi::aarch64::{CAUSE, ERROR_MASK, OUTSIDE_ERROR, TRAP_PAGE_CALL};

/// `ESR_EL1.EC` of an `SVC` from AArch64.
pub const SVC: u64 = 0x15;
/// Of an instruction abort from a lower level.
pub const INSTRUCTION_ABORT: u64 = 0x20;
/// Of a data abort from a lower level.
pub const DATA_ABORT: u64 = 0x24;

/// `ISS.FnV` of an abort: the fault address is not valid.
pub const FNV: u64 = 1 << 10;

/// An entry from EL0 at its synchronous vector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A trap: the `SVC` of the trap page.
    Trap,
    /// An `SVC` outside the trap page, at `address`: a fault to the
    /// program.
    Outside {
        /// Where the `SVC` is.
        address: u64,
    },
    /// Any other fault, with its words.
    Fault {
        /// `columen_abi::fault::CAUSE`: [`CAUSE`] plus the class.
        cause: u64,
        /// `columen_abi::fault::ERROR`: the syndrome's low 25 bits, or
        /// [`OUTSIDE_ERROR`] for an access above every program's
        /// address.
        error: u64,
        /// The address the abort was at, or where the instruction is.
        address: u64,
    },
}

/// What an entry from EL0 is, from `ESR_EL1` (`syndrome`), `ELR_EL1`
/// (`at`), `FAR_EL1` (`address`) and where the thread's trap page is.
#[must_use]
pub const fn entry(syndrome: u64, at: u64, address: u64, trap_page: u64) -> Entry {
    let class = (syndrome >> 26) & 0x3f;
    if class == SVC {
        // `ELR_EL1` is the instruction after the `SVC`.
        let svc = at.wrapping_sub(4);
        return if svc == trap_page.wrapping_add(TRAP_PAGE_CALL) {
            Entry::Trap
        } else {
            Entry::Outside { address: svc }
        };
    }
    let abort = class == INSTRUCTION_ABORT || class == DATA_ABORT;
    // `ISS.FnV`: `FAR_EL1` is not valid, and may hold an address of an
    // earlier fault, even a kernel's: none is said.
    let address = if abort && syndrome & FNV != 0 {
        0
    } else {
        address
    };
    let error = if abort && address >= USER_END {
        OUTSIDE_ERROR
    } else {
        syndrome & ERROR_MASK
    };
    Entry::Fault {
        cause: CAUSE | class,
        error,
        address: if abort { address } else { at },
    }
}

/// Whether a fault at EL1 was the stack running over (A64-12): the
/// stack pointer it came with is below the stack's `bottom`, or the
/// address it faulted at is in the guard page just below it.
#[must_use]
pub const fn overflowed(stack: u64, address: u64, bottom: u64) -> bool {
    let guard = bottom.saturating_sub(super::tables::PAGE);
    stack < bottom || (address >= guard && address < bottom)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: u64 = 0x8000_3000;

    #[test]
    fn only_the_trap_pages_svc_is_a_trap() {
        let svc = SVC << 26 | 1 << 25;
        assert_eq!(entry(svc, PAGE + 4, 0, PAGE), Entry::Trap);
        assert_eq!(
            entry(svc, 0x8000_0024, 0, PAGE),
            Entry::Outside {
                address: 0x8000_0020
            }
        );
        // One past it, or from the page before: not the call.
        assert!(matches!(
            entry(svc, PAGE + 8, 0, PAGE),
            Entry::Outside { .. }
        ));
        assert!(matches!(entry(svc, PAGE, 0, PAGE), Entry::Outside { .. }));
    }

    #[test]
    fn a_fault_has_the_abis_words() {
        // A data abort at a program's address: level 3 translation.
        let esr = DATA_ABORT << 26 | 1 << 25 | 0b00_0111;
        assert_eq!(
            entry(esr, 0x8000_0010, 0x9000_0000, PAGE),
            Entry::Fault {
                cause: 0x64,
                error: esr & ERROR_MASK,
                address: 0x9000_0000
            }
        );
        // Above every program's: always the same error.
        for dfsc in [0b00_0111, 0b00_1101, 0b00_0100] {
            let esr = DATA_ABORT << 26 | dfsc;
            assert_eq!(
                entry(esr, 0x8000_0010, USER_END + 0x1000, PAGE),
                Entry::Fault {
                    cause: 0x64,
                    error: OUTSIDE_ERROR,
                    address: USER_END + 0x1000
                }
            );
        }
        // An undefined instruction is class 0, cause 0x40, never 0.
        assert_eq!(
            entry(1 << 25, 0x8000_0010, 0, PAGE),
            Entry::Fault {
                cause: 0x40,
                error: 0,
                address: 0x8000_0010
            }
        );
        // FAR not valid (an external abort): no address, whatever FAR
        // still held.
        let esr = DATA_ABORT << 26 | FNV | 0b01_0000;
        assert_eq!(
            entry(esr, 0x8000_0010, 0xffff_0000_4008_0000, PAGE),
            Entry::Fault {
                cause: 0x64,
                error: esr & ERROR_MASK,
                address: 0
            }
        );
        // BRK: where the instruction is.
        let brk = 0x3c << 26 | 1 << 25 | 1;
        assert_eq!(
            entry(brk, 0x8000_0010, 0xdead, PAGE),
            Entry::Fault {
                cause: 0x7c,
                error: brk & ERROR_MASK,
                address: 0x8000_0010
            }
        );
    }

    #[test]
    fn a_stack_that_ran_over_is_told_from_another_fault() {
        let bottom = 0xffff_ffff_c009_8000;
        assert!(overflowed(bottom - 0x10, bottom - 0x8, bottom));
        assert!(overflowed(bottom + 0x10, bottom - 0x1000, bottom));
        assert!(!overflowed(bottom + 0x10, bottom - 0x1008, bottom));
        assert!(!overflowed(bottom, 0x4000_0000, bottom));
    }
}
