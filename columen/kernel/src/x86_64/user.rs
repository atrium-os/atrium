//! A program's registers on x86-64, for the entries written once
//! ([`crate::user`]).

use crate::call::{Entry, Interrupt};
use crate::trap;
use crate::user::{Meant, Place};
use columen_abi::x86_64::{
    Register, CAPABILITY, INFO, OUTSIDE_ERROR, SECOND, TIMEOUT, TRAP, WORDS,
};
use columen_hal::elf;
use columen_hal::x86_64::descriptors::vector;
use columen_hal::x86_64::registers::{self, Refused, Registers, USER_END};
use columen_hal::x86_64::{apic, legacy, outside_vector, syscall, SERVE_VECTOR, TIMER_VECTOR};

/// The words of a thread's registers.
const IMAGE: usize = 20;
const _: () = assert!(columen_abi::x86_64::REGISTER_IMAGE == 20 && registers::WORDS == 20);
const _: () = assert!(syscall::CALL_BYTES.len() == 2 && WORDS.len() == crate::user::WORDS);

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

/// The kind of fault the processor's exception `vector` is.
fn kind(vector: u64) -> columen_abi::Fault {
    use columen_abi::Fault as F;
    match vector {
        0 | 4 | 5 => F::Arithmetic,
        1 | 3 => F::Breakpoint,
        6 => F::UndefinedInstruction,
        10..=13 => F::Protection,
        14 => F::Page,
        16 | 19 => F::FloatingPoint,
        17 => F::Alignment,
        21 => F::Cfi,
        _ => F::Other,
    }
}

impl crate::user::Registers for Registers {
    type Image = [u64; IMAGE];
    type Refused = Refused;
    type Able = ();
    const CALL_LENGTH: u64 = 2;
    // `SYSCALL` leaves the address after it in `rcx`.
    const DISPATCHES: bool = true;
    const MACHINE: elf::Machine = elf::Machine::X86_64;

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
        [0; IMAGE]
    }
    fn image(&self) -> Self::Image {
        registers::words(self)
    }
    fn from_image(image: &Self::Image) -> Self {
        let [general @ .., instruction, flags, fs_base, gs_base] = *image;
        Registers {
            general,
            instruction,
            flags,
            fs_base,
            gs_base,
        }
    }
    fn clean(&self, (): ()) -> Result<Self, Refused> {
        registers::clean(self)
    }
    fn first(instruction: u64, stack: u64) -> Self {
        let mut start = Registers {
            instruction,
            ..Registers::default()
        };
        if let Some(word) = start.general.get_mut(registers::STACK) {
            *word = stack;
        }
        start
    }
    fn begin(entry: u64, stack: u64, argument: u64) -> Self {
        // A function that was called finds the address it returns to
        // on its stack: here a zero.
        let mut start = Self::first(entry, stack.saturating_sub(8));
        if let Some(word) = start.general.get_mut(usize::from(Register::Rdi.raw())) {
            *word = argument;
        }
        start
    }
    fn trap_page_word(word: u64) -> u64 {
        syscall::trap_page_word(word)
    }
    fn meant(vector: u64, error: u64, address: u64) -> Meant {
        let paged = vector == u64::from(vector::PAGE_FAULT);
        // An address above every program's: the processor's error
        // code would say whether the kernel has a page there
        // (review finding C-F-1).
        let outside = paged && address >= USER_END;
        Meant {
            kind: kind(vector),
            // Only a page fault is about an address: nothing left over
            // from an earlier one is told with another fault.
            address: if paged { address } else { 0 },
            error: if outside { OUTSIDE_ERROR } else { error },
            cause: vector,
        }
    }
}

impl From<trap::Entry> for Entry {
    fn from(entry: trap::Entry) -> Entry {
        match entry {
            trap::Entry::Call => Entry::Call,
            trap::Entry::Fault {
                vector,
                error,
                address,
            } => Entry::Fault {
                vector,
                error,
                address,
            },
            trap::Entry::Interrupt(vector) => Entry::Interrupt(match vector {
                SERVE_VECTOR => Interrupt::Serve,
                TIMER_VECTOR => Interrupt::Timer,
                // An interrupt that went away before it was taken:
                // nothing is owed for it, and the controller is not
                // told. The same from the old interrupt controllers,
                // which are masked and can still say this much:
                // nothing is in service there.
                apic::SPURIOUS_VECTOR => Interrupt::Gone,
                vector if legacy::spurious(vector) => Interrupt::Gone,
                vector => match outside_vector(u64::from(vector)) {
                    Some(n) => Interrupt::Outside(n),
                    None => Interrupt::Unknown,
                },
            }),
        }
    }
}

impl<'a, W: columen_hal::ram::Words> From<&'a mut super::boot::Booted<W>>
    for crate::first::Boot<'a, W>
{
    fn from(booted: &'a mut super::boot::Booted<W>) -> Self {
        crate::first::Boot {
            kernel: &mut booted.kernel,
            root: booted.root,
            seed: &mut booted.seed,
            told: &booted.told,
            core: booted.facts.core,
        }
    }
}
