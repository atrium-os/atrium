//! A program's registers on arm64, for the entries written once
//! ([`crate::user`]).

use crate::user::{Meant, Place};
use columen_abi::aarch64::{
    CAPABILITY, CAUSE, INFO, OUTSIDE_ERROR, REGISTER_IMAGE, SECOND, TIMEOUT, TRAP, TRAP_PAGE_CODE,
    TRAP_PAGE_FILL, WORDS,
};
use columen_abi::Access;
use columen_hal::aarch64::registers::{self, Features, Refused, Registers, USER_END};
use columen_hal::aarch64::trap;
use columen_hal::elf;

const _: () = assert!(REGISTER_IMAGE == 35 && registers::WORDS == 35);
const _: () = assert!(WORDS.len() == crate::user::WORDS);

/// The register of a word.
fn number(place: Place) -> usize {
    let register = match place {
        Place::Trap => TRAP,
        Place::Capability => CAPABILITY,
        Place::Info => INFO,
        Place::Second => SECOND,
        Place::Timeout => TIMEOUT,
        Place::Word(n) => match WORDS.get(n) {
            Some(register) => *register,
            None => return usize::MAX,
        },
    };
    usize::from(register.raw())
}

/// `ESR_EL1` again, of what the entry kept of it
/// ([`trap::Entry::Fault`]): its class and its low 25 bits.
fn syndrome(cause: u64, error: u64) -> u64 {
    (cause & (CAUSE - 1)).wrapping_shl(26) | error
}

/// Whether a class is an abort, which is about an address.
fn aborts(class: u64) -> bool {
    class == trap::INSTRUCTION_ABORT || class == trap::DATA_ABORT
}

/// The kind of fault an exception of this class is, with the word the
/// processor gave (Arm ARM, `ESR_EL1.EC`).
fn kind(class: u64, error: u64) -> columen_abi::Fault {
    use columen_abi::Fault as F;
    // The status of an abort: up to 0b001111 it is what the tables
    // say.
    let status = error & 0x3f;
    match class {
        // One it does not know, or of a unit no program is given
        // (floating point off, SVE, SME).
        0x00 | 0x07 | 0x19 | 0x1d => F::UndefinedInstruction,
        // Branch target, pointer authentication.
        0x0d | 0x1c => F::Cfi,
        // A wait it may not make, an illegal state, a system register.
        0x01 | 0x0e | 0x18 => F::Protection,
        trap::INSTRUCTION_ABORT | trap::DATA_ABORT => match status {
            0b10_0001 => F::Alignment,
            0b01_0001 => F::TagMismatch,
            0..=0b1111 => F::Page,
            _ => F::Other,
        },
        // The instruction's own address, the stack pointer's.
        0x22 | 0x26 => F::Alignment,
        0x2c => F::FloatingPoint,
        // A breakpoint, a step, a watchpoint, `BRK`.
        0x30 | 0x32 | 0x34 | 0x3c => F::Breakpoint,
        _ => F::Other,
    }
}

impl crate::user::Registers for Registers {
    type Image = [u64; registers::WORDS];
    type Refused = Refused;
    type Able = Features;
    const CALL_LENGTH: u64 = 4;
    // `SVC` leaves the address after it in no register a program can
    // read, and no register of the program's can be spent on it: until
    // that is settled (the note on arm64 §7) no program can ask for it.
    const DISPATCHES: bool = false;
    const MACHINE: elf::Machine = elf::Machine::Aarch64;

    #[inline]
    fn get(&self, place: Place) -> u64 {
        self.general.get(number(place)).copied().unwrap_or(0)
    }
    #[inline]
    fn set(&mut self, place: Place, value: u64) {
        if let Some(word) = self.general.get_mut(number(place)) {
            *word = value;
        }
    }
    fn instruction(&self) -> u64 {
        self.instruction
    }
    fn go_to(&mut self, address: u64) {
        self.instruction = address;
    }
    fn blank() -> Self::Image {
        [0; registers::WORDS]
    }
    fn image(&self) -> Self::Image {
        self.words()
    }
    fn from_image(image: &Self::Image) -> Self {
        Registers::from_words(image)
    }
    fn clean(&self, able: Features) -> Result<Self, Refused> {
        registers::clean(self, able).map(|clean| *clean.registers())
    }
    fn first(instruction: u64, stack: u64) -> Self {
        Registers {
            instruction,
            stack,
            // Even timing where the processor has it: `clean` takes it
            // out where it has not.
            state: registers::DIT,
            ..Registers::default()
        }
    }
    fn begin(entry: u64, stack: u64, argument: u64) -> Self {
        // The address it returns to is in `x30`: a zero.
        let mut start = Self::first(entry, stack);
        if let Some(word) = start.general.first_mut() {
            *word = argument;
        }
        start
    }
    fn trap_page_word(word: u64) -> u64 {
        if word == 0 {
            return u64::from_le_bytes(TRAP_PAGE_CODE);
        }
        let fill = u64::from(u32::from_le_bytes(TRAP_PAGE_FILL));
        fill | fill.wrapping_shl(32)
    }
    fn meant(cause: u64, error: u64, address: u64) -> Meant {
        let class = cause & (CAUSE - 1);
        let paged = aborts(class);
        let outside = paged && address >= USER_END;
        Meant {
            kind: kind(class, error),
            address: if paged { address } else { 0 },
            error: if outside { OUTSIDE_ERROR } else { error },
            cause,
        }
    }
    fn may_be_stale(cause: u64, error: u64) -> Option<Access> {
        let syndrome = syndrome(cause, error);
        trap::may_be_stale(syndrome).then(|| trap::access(syndrome))
    }
}

/// The boot leaves one core, number 0.
impl<'a, W: columen_hal::ram::Words> From<&'a mut super::boot::Booted<W>>
    for crate::first::Boot<'a, W>
{
    fn from(booted: &'a mut super::boot::Booted<W>) -> Self {
        crate::first::Boot {
            kernel: &mut booted.kernel,
            root: booted.root,
            seed: &mut booted.seed,
            told: &booted.told,
            core: 0,
        }
    }
}
