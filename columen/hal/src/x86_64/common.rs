//! What the processors of a machine have in common (the note on vector
//! registers, §3): each is asked for the instructions that programs may
//! use beyond the least, and the kernel tells programs what all of
//! them have (`columen_abi::processors`).
//!
//! The list is one of names, and every bit of it was looked up: a bit
//! of the processor's that is not here is never handed on, so a new
//! kind of instruction that needs something of the kernel's cannot
//! reach a program by accident.

use crate::x86_64::extended::component;
use columen_abi::processors::Processors;
use columen_abi::x86_64::Can;

const EAX: usize = 0;
const EBX: usize = 1;
const ECX: usize = 2;

/// Which registers an instruction needs that the kernel may have left
/// off. A processor goes on naming its instructions then.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Needs {
    /// None but those that are always on.
    Nothing,
    /// The upper halves of the AVX registers.
    Avx,
    /// Those and all of AVX-512's.
    Avx512,
}

impl Needs {
    const fn mask(self) -> u64 {
        match self {
            Needs::Nothing => component::SSE,
            Needs::Avx => component::SSE | component::AVX,
            Needs::Avx512 => component::SSE | component::AVX | component::AVX_512,
        }
    }
}

/// Where a processor says it: the leaf and the subleaf, the register,
/// the bit; and what it needs.
const fn row(can: Can) -> (u32, u32, usize, u32, Needs) {
    match can {
        Can::Sse3 => (1, 0, ECX, 0, Needs::Nothing),
        Can::CarrylessMultiply => (1, 0, ECX, 1, Needs::Nothing),
        Can::Ssse3 => (1, 0, ECX, 9, Needs::Nothing),
        Can::FusedMultiplyAdd => (1, 0, ECX, 12, Needs::Avx),
        Can::Sse41 => (1, 0, ECX, 19, Needs::Nothing),
        Can::Sse42 => (1, 0, ECX, 20, Needs::Nothing),
        Can::MoveBigEndian => (1, 0, ECX, 22, Needs::Nothing),
        Can::CountOnes => (1, 0, ECX, 23, Needs::Nothing),
        Can::Aes => (1, 0, ECX, 25, Needs::Nothing),
        Can::Avx => (1, 0, ECX, 28, Needs::Avx),
        Can::HalfFloats => (1, 0, ECX, 29, Needs::Avx),
        Can::Bits1 => (7, 0, EBX, 3, Needs::Nothing),
        Can::Avx2 => (7, 0, EBX, 5, Needs::Avx),
        Can::Bits2 => (7, 0, EBX, 8, Needs::Nothing),
        Can::Avx512 => (7, 0, EBX, 16, Needs::Avx512),
        Can::Avx512Dq => (7, 0, EBX, 17, Needs::Avx512),
        Can::LongCarry => (7, 0, EBX, 19, Needs::Nothing),
        Can::Avx512Ifma => (7, 0, EBX, 21, Needs::Avx512),
        Can::Avx512Cd => (7, 0, EBX, 28, Needs::Avx512),
        Can::Sha256 => (7, 0, EBX, 29, Needs::Nothing),
        Can::Avx512Bw => (7, 0, EBX, 30, Needs::Avx512),
        Can::Avx512Vl => (7, 0, EBX, 31, Needs::Avx512),
        Can::Avx512Vbmi => (7, 0, ECX, 1, Needs::Avx512),
        Can::Avx512Vbmi2 => (7, 0, ECX, 6, Needs::Avx512),
        Can::GaloisField => (7, 0, ECX, 8, Needs::Nothing),
        Can::WideAes => (7, 0, ECX, 9, Needs::Avx),
        Can::WideCarrylessMultiply => (7, 0, ECX, 10, Needs::Avx),
        Can::Avx512Vnni => (7, 0, ECX, 11, Needs::Avx512),
        Can::Avx512Bitalg => (7, 0, ECX, 12, Needs::Avx512),
        Can::Avx512CountOnes => (7, 0, ECX, 14, Needs::Avx512),
        Can::Sha512 => (7, 1, EAX, 0, Needs::Avx),
        Can::AvxVnni => (7, 1, EAX, 4, Needs::Avx),
        Can::AvxIfma => (7, 1, EAX, 23, Needs::Avx),
        Can::CountZeros => (0x8000_0001, 0, ECX, 5, Needs::Nothing),
    }
}

/// What this processor can do with the registers in `mask` turned on.
#[must_use]
pub fn of(cpuid: impl Fn(u32, u32) -> [u32; 4], mask: u64) -> u64 {
    // The highest leaf, the highest extended one, and the highest
    // subleaf of leaf 7: a processor answers for a leaf it does not
    // have with another's words.
    let [highest, ..] = cpuid(0, 0);
    let [extended, ..] = cpuid(0x8000_0000, 0);
    let seventh = if highest >= 7 { cpuid(7, 0)[EAX] } else { 0 };
    let mut found = 0;
    for can in Can::ALL.iter().copied() {
        let (leaf, subleaf, register, bit, needs) = row(can);
        let there = match leaf {
            0x8000_0000.. => leaf <= extended,
            _ => leaf <= highest && subleaf <= seventh,
        };
        if !there || mask & needs.mask() != needs.mask() {
            continue;
        }
        let word = cpuid(leaf, subleaf).get(register).copied().unwrap_or(0);
        if word.checked_shr(bit).unwrap_or(0) & 1 == 1 {
            found |= can.bit();
        }
    }
    found
}

/// What programs are told: what all processors `can` do, the registers
/// that are on, and how many bytes they take in the standard form, which
/// this processor is asked once they are on.
#[must_use]
pub fn told(cpuid: impl Fn(u32, u32) -> [u32; 4], can: u64, mask: u64) -> Processors {
    let [_, bytes, ..] = cpuid(0xd, 0);
    Processors {
        can,
        registers: mask,
        saved: u64::from(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: u64 = component::X87 | component::SSE | component::AVX | component::AVX_512;

    /// A processor that says all of it, and more than is known.
    fn everything(leaf: u32, _: u32) -> [u32; 4] {
        match leaf {
            0 => [0x20, 0, 0, 0],
            0x8000_0000 => [0x8000_0008, 0, 0, 0],
            _ => [u32::MAX; 4],
        }
    }

    #[test]
    fn a_processor_with_everything_can_do_all_that_has_a_name_and_no_more() {
        let named = Can::ALL.iter().fold(0, |all, can| all | can.bit());
        assert_eq!(of(everything, ALL), named);
    }

    /// Each name stands for one bit of the processor's, and no two
    /// for the same.
    #[test]
    fn a_bit_the_processor_does_not_say_takes_its_own_name_away() {
        let whole = of(everything, ALL);
        for can in Can::ALL {
            let (leaf, subleaf, register, bit, _) = row(*can);
            let lacks = |l: u32, s: u32| {
                let mut said = everything(l, s);
                if (l, s) == (leaf, subleaf) {
                    if let Some(word) = said.get_mut(register) {
                        *word &= !(1 << bit);
                    }
                }
                said
            };
            assert_eq!(of(lacks, ALL), whole & !can.bit(), "{can:?}");
        }
    }

    /// With registers off, what needs them is not said, though the
    /// processor goes on saying it.
    #[test]
    fn nothing_is_said_that_needs_registers_that_are_off() {
        let sse = component::X87 | component::SSE;
        let plain = of(everything, sse);
        let avx = of(everything, sse | component::AVX);
        for (can, in_plain, in_avx) in [
            (Can::Aes, true, true),
            (Can::Sha256, true, true),
            (Can::GaloisField, true, true),
            (Can::Avx, false, true),
            (Can::Avx2, false, true),
            (Can::WideAes, false, true),
            (Can::Avx512, false, false),
            (Can::Avx512Vbmi2, false, false),
        ] {
            assert_eq!(plain & can.bit() != 0, in_plain, "{can:?}");
            assert_eq!(avx & can.bit() != 0, in_avx, "{can:?}");
        }
        // One part of AVX-512's registers is not all of them.
        let some = component::AVX_512 & component::AVX_512.wrapping_sub(1);
        assert_eq!(of(everything, sse | component::AVX | some), avx);
    }

    /// Leaves above the highest are answered with another leaf's
    /// words: they are not asked.
    #[test]
    fn a_leaf_the_processor_does_not_have_says_nothing() {
        let small = |leaf, subleaf| match leaf {
            0 => [1, 0, 0, 0],
            0x8000_0000 => [0x8000_0000, 0, 0, 0],
            _ => everything(leaf, subleaf),
        };
        let can = of(small, ALL);
        for of in Can::ALL {
            assert_eq!(can & of.bit() != 0, row(*of).0 == 1, "{of:?}");
        }
        let no_second = |leaf, subleaf| match (leaf, subleaf) {
            (7, 0) => [0, u32::MAX, u32::MAX, u32::MAX],
            _ => everything(leaf, subleaf),
        };
        let can = of(no_second, ALL);
        assert_eq!(can & (Can::Sha512.bit() | Can::AvxVnni.bit()), 0);
        assert_ne!(can & Can::Avx2.bit(), 0);
    }
}
