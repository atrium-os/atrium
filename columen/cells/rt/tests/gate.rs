//! The trap's instructions, run on a host against a stand-in for the
//! trap page: a stub that changes each register the ABI names by its
//! own amount and overwrites the two the processor does. So each
//! field of [`Registers`] is seen to go in and come back in the
//! register `columen_abi::x86_64` gives it.
#![cfg(target_arch = "x86_64")]
#![allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    missing_docs
)]

use columen_abi::x86_64::{Register, CAPABILITY, INFO, SECOND, TIMEOUT, TRAP, WORDS};
use columen_rt::arch::x86_64::{counter, TrapPage};
use columen_rt::{Gate, Registers};

core::arch::global_asm!(
    ".global columen_rt_test_stub",
    "columen_rt_test_stub:",
    "add rax, 1",
    "add rdi, 2",
    "add rsi, 3",
    "add rdx, 4",
    "add r10, 5",
    "add r8, 6",
    "add r9, 7",
    "add r12, 8",
    "add r13, 9",
    "add r14, 10",
    "add r15, 11",
    "mov rcx, 0x5555",
    "mov r11, 0x6666",
    "ret",
);

unsafe extern "C" {
    safe fn columen_rt_test_stub();
}

#[test]
fn each_field_travels_in_the_register_the_abi_names() {
    // The stub's amounts, by the ABI's names for the registers.
    assert_eq!(
        (TRAP, CAPABILITY, INFO, SECOND, TIMEOUT),
        (
            Register::Rax,
            Register::Rdi,
            Register::Rsi,
            Register::Rdx,
            Register::R10
        )
    );
    assert_eq!(
        WORDS,
        [
            Register::R8,
            Register::R9,
            Register::R12,
            Register::R13,
            Register::R14,
            Register::R15
        ]
    );
    let address = columen_rt_test_stub as *const () as usize as u64;
    // SAFETY: the stub holds instructions that change registers the
    // trap names and return; it stands where a trap page would.
    let page = unsafe { TrapPage::at(address) };
    let mut r = Registers {
        trap: 0x100,
        capability: 0x200,
        info: 0x300,
        second: 0x400,
        timeout: 0x500,
        words: [0x600, 0x700, 0x800, 0x900, 0xa00, 0xb00],
    };
    // Locals the compiler may keep in registers across the trap.
    let (kept_a, kept_b) = (
        std::hint::black_box(0x1111u64),
        std::hint::black_box(0x2222u64),
    );
    page.enter(&mut r);
    assert_eq!(
        r,
        Registers {
            trap: 0x101,
            capability: 0x202,
            info: 0x303,
            second: 0x404,
            timeout: 0x505,
            words: [0x606, 0x707, 0x808, 0x909, 0xa0a, 0xb0b],
        }
    );
    assert_eq!((kept_a, kept_b), (0x1111, 0x2222));
}

#[test]
fn the_counter_counts_on() {
    let first = counter();
    let second = counter();
    assert!(second > first);
}
