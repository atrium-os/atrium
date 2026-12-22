//! The ways into the kernel that are not an exception or interrupt,
//! on x86-64: which of them there is, and every register that says
//! so (hardware layer design §5b, H3-3).
//!
//! There is one: `SYSCALL` from 64-bit code. Its entry is given to
//! the processor here, with the flags it clears on the way in. The
//! two others the processor has are closed: `SYSCALL` from 32-bit
//! code leads to an entry of its own that is never a call, and
//! `SYSENTER` is given no code segment, so the processor refuses it
//! with a fault in the program that tried.
//!
//! The kernel itself never uses GS. The entry of `SYSCALL` arrives
//! on the program's stack and has no register to find the kernel's
//! with, so it alone exchanges the program's GS base for the
//! kernel's, takes the stack from the core's page, and exchanges
//! them back at once. No other entry touches GS, so there is no
//! entry that has to find out whose base is loaded (review finding
//! C-H3-3: that question, answered from the saved privilege level,
//! is wrong inside the entry of `SYSCALL`).

use crate::descriptors::{flag, KERNEL_CODE, KERNEL_DATA, USER_CODE, USER_DATA};
use crate::features::control::Registers;
use crate::paging::{IMAGE, IMAGE_END};

/// The register with the segments of `SYSCALL` and `SYSRET`.
pub const STAR: u32 = 0xc000_0081;
/// The register with the entry of `SYSCALL` from 64-bit code.
pub const LSTAR: u32 = 0xc000_0082;
/// The register with the entry of `SYSCALL` from 32-bit code.
pub const CSTAR: u32 = 0xc000_0083;
/// The register with the flags `SYSCALL` clears.
pub const FMASK: u32 = 0xc000_0084;
/// The register with the code segment of `SYSENTER`.
pub const SYSENTER_CS: u32 = 0x174;
/// The register with the stack of `SYSENTER`.
pub const SYSENTER_ESP: u32 = 0x175;
/// The register with the entry of `SYSENTER`.
pub const SYSENTER_EIP: u32 = 0x176;
/// The register `SWAPGS` exchanges the base of GS with.
pub const KERNEL_GS_BASE: u32 = 0xc000_0102;

// `SYSCALL` takes the kernel's data segment to be the one after its
// code segment; `SYSRET`, which the kernel never executes, would
// take user code to be the one after user data.
const _: () = assert!(KERNEL_DATA == KERNEL_CODE + 8 && USER_CODE == USER_DATA + 8);

/// What [`STAR`] holds: the kernel's code segment for the way in,
/// and the segment before user data for a way out the kernel does
/// not use.
pub const STAR_VALUE: u64 = 0x10 << 48 | 0x08 << 32;
const _: () = assert!(KERNEL_CODE == 0x08 && USER_DATA == 0x10 + 8 + 3);

/// The flags `SYSCALL` clears on the way in. Interrupts, since the
/// kernel runs with them off. The trap flag, or the kernel would be
/// stepped. Direction, which compiled code takes to be clear.
/// Alignment check, which in the kernel is the permission to touch
/// user memory. And nested task: the kernel leaves by `IRETQ`, which
/// faults in the kernel when that flag is set, and a program can set
/// it with `POPF`. Resume, which is nobody's to have in the kernel.
pub const FMASK_VALUE: u64 = flag::TRAP
    | flag::INTERRUPTS
    | flag::DIRECTION
    | flag::NESTED_TASK
    | flag::RESUME
    | flag::ALIGNMENT_CHECK;

/// What the entry code puts where an exception has its vector, for
/// an entry by `SYSCALL` from 64-bit code.
pub const CALL: u64 = 256;
/// The same for `SYSCALL` from 32-bit code, which no program can be
/// running: the segment table has no 32-bit code segment.
pub const CALL_32: u64 = 257;

/// Where in a core's page of tables its task state segment begins.
/// The segment table is at the start.
pub const TASK_AT: u64 = 0x100;
/// Where in that page the stack for entries from user mode is
/// written: the task state segment's first stack pointer. The entry
/// of `SYSCALL` reads it there, so it and the processor use the same
/// word.
pub const STACK_AT: u64 = TASK_AT + 4;
/// Where in that page the entry of `SYSCALL` keeps the program's
/// stack pointer for the two instructions it has nowhere else.
pub const SCRATCH_AT: u64 = 0x200;

/// Where the processor enters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entries {
    /// At `SYSCALL` from 64-bit code.
    pub call: u64,
    /// At `SYSCALL` from 32-bit code.
    pub call_32: u64,
}

/// Why the registers could not be set.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// An entry is not an address of the kernel's image, or the
    /// core's page not one of the kernel's half.
    Address(u64),
    /// This register did not read back as written; what it read.
    Register(u32, u64),
}

/// Every register and its value, in the order they are written.
#[must_use]
pub const fn list(entries: Entries, page: u64) -> [(u32, u64); 8] {
    [
        (STAR, STAR_VALUE),
        (LSTAR, entries.call),
        (CSTAR, entries.call_32),
        (FMASK, FMASK_VALUE),
        // No segment: the processor refuses `SYSENTER` in the
        // program that tried (a general protection fault; an AMD
        // processor knows no such instruction in 64-bit mode).
        (SYSENTER_CS, 0),
        (SYSENTER_ESP, 0),
        (SYSENTER_EIP, 0),
        (KERNEL_GS_BASE, page),
    ]
}

/// Set the registers of this core and read each back. `page` is the
/// address of the core's page of tables as the kernel reaches it.
///
/// # Errors
/// An address the processor would not take or the kernel does not
/// own, before anything is written; the first register that read
/// back otherwise, the ones after it not written.
pub fn apply(r: &mut impl Registers, entries: Entries, page: u64) -> Result<(), Refused> {
    for entry in [entries.call, entries.call_32] {
        if !(IMAGE..IMAGE_END).contains(&entry) {
            return Err(Refused::Address(entry));
        }
    }
    // The kernel's half, of four levels of tables.
    if page < 0xffff_8000_0000_0000 || !page.is_multiple_of(crate::paging::PAGE) {
        return Err(Refused::Address(page));
    }
    for (number, value) in list(entries, page) {
        r.set_msr(number, value);
        let read = r.msr(number);
        if read != value {
            return Err(Refused::Register(number, read));
        }
    }
    Ok(())
}

/// The page every address space has for making calls, as bytes: the
/// instruction and a return. Only here may a `SYSCALL` be (kernel
/// spec §5.2); the rest is breakpoints, so that running into it
/// stops in the program.
pub const TRAP_PAGE_CODE: [u8; 3] = [0x0f, 0x05, 0xc3];
/// What the rest of the page is filled with: `INT3`.
pub const TRAP_PAGE_FILL: u8 = 0xcc;
/// Where in the page the one `SYSCALL` is.
pub const TRAP_PAGE_CALL: u64 = 0;
/// The bytes of `SYSCALL`.
pub const CALL_BYTES: [u8; 2] = [0x0f, 0x05];

/// One word of the trap page: the stub in the first, and the fill
/// in every other.
#[must_use]
pub fn trap_page_word(word: u64) -> u64 {
    let mut bytes = [TRAP_PAGE_FILL; 8];
    if word == 0 {
        for (to, from) in bytes.iter_mut().zip(TRAP_PAGE_CODE) {
            *to = from;
        }
    }
    u64::from_le_bytes(bytes)
}

/// The trap page, a word for each eight bytes.
#[must_use]
pub fn trap_page() -> [u64; 512] {
    let mut words = [0u64; 512];
    for (i, word) in (0u64..).zip(words.iter_mut()) {
        *word = trap_page_word(i);
    }
    words
}

/// Every place in `words`, taken as bytes, where a `SYSCALL` begins.
pub fn calls_in(words: &[u64]) -> impl Iterator<Item = u64> + '_ {
    let byte = |at: usize| {
        words
            .get(at / 8)
            .and_then(|word| word.to_le_bytes().get(at % 8).copied())
    };
    (0..words.len().saturating_mul(8)).filter_map(move |at| {
        let pair = [byte(at)?, byte(at.checked_add(1)?)?];
        (pair == CALL_BYTES).then(|| u64::try_from(at).ok())?
    })
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    #[derive(Default)]
    struct Fake {
        registers: BTreeMap<u32, u64>,
        writes: Vec<u32>,
        stuck: Option<u32>,
    }

    impl Registers for Fake {
        fn cr0(&self) -> u64 {
            panic!("CR0 read")
        }
        fn set_cr0(&mut self, _: u64) {
            panic!("CR0 written")
        }
        fn cr4(&self) -> u64 {
            panic!("CR4 read")
        }
        fn set_cr4(&mut self, _: u64) {
            panic!("CR4 written")
        }
        fn msr(&self, number: u32) -> u64 {
            self.registers.get(&number).copied().unwrap_or(0x5a5a)
        }
        fn set_msr(&mut self, number: u32, value: u64) {
            self.writes.push(number);
            if self.stuck != Some(number) {
                self.registers.insert(number, value);
            }
        }
    }

    const ENTRIES: Entries = Entries {
        call: IMAGE + 0x1000,
        call_32: IMAGE + 0x1040,
    };
    const PAGE_OF_CORE: u64 = 0xffff_8000_0123_4000;

    #[test]
    fn the_registers_of_the_ways_in_are_what_the_manuals_say() {
        // Written out: SYSCALL loads CS from bits 32 to 47 and SS
        // from that plus 8; SYSRET to 64-bit code would load CS from
        // bits 48 to 63 plus 16 and SS from that plus 8.
        assert_eq!(STAR_VALUE, 0x0010_0008_0000_0000);
        assert_eq!((STAR_VALUE >> 32) & 0xffff, 0x08);
        assert_eq!(((STAR_VALUE >> 32) & 0xffff) + 8, u64::from(KERNEL_DATA));
        assert_eq!(((STAR_VALUE >> 48) + 16) | 3, u64::from(USER_CODE));
        assert_eq!(((STAR_VALUE >> 48) + 8) | 3, u64::from(USER_DATA));
        // TF 8, IF 9, DF 10, NT 14, RF 16, AC 18.
        assert_eq!(
            FMASK_VALUE,
            0x100 | 0x200 | 0x400 | 0x4000 | 0x1_0000 | 0x4_0000
        );
        assert_eq!(
            [STAR, LSTAR, CSTAR, FMASK, KERNEL_GS_BASE],
            [
                0xc000_0081,
                0xc000_0082,
                0xc000_0083,
                0xc000_0084,
                0xc000_0102
            ]
        );
        assert_eq!(
            [SYSENTER_CS, SYSENTER_ESP, SYSENTER_EIP],
            [0x174, 0x175, 0x176]
        );
        // The stack the processor takes at an entry from user mode
        // is at byte 4 of the task state segment.
        assert_eq!(STACK_AT, TASK_AT + 4);
        assert!(SCRATCH_AT >= TASK_AT + u64::from(crate::descriptors::TSS_BYTES));
    }

    /// A processor refuses with a fault what the translator in the
    /// cloud takes: an address register given what is no address, a
    /// mask with a bit above its 32. For the ends of what `apply`
    /// lets through.
    #[test]
    fn no_register_is_given_what_a_processor_refuses() {
        let canonical = |a: u64| a >> 47 == 0 || a >> 47 == 0x1_ffff;
        for call in [IMAGE, IMAGE + 0x1000, IMAGE_END - 1] {
            for page in [0xffff_8000_0000_0000, PAGE_OF_CORE, 0xffff_ffff_ffff_f000] {
                let entries = Entries {
                    call,
                    call_32: call,
                };
                let mut fake = Fake::default();
                assert_eq!(apply(&mut fake, entries, page), Ok(()));
                for (number, value) in list(entries, page) {
                    match number {
                        LSTAR | CSTAR | KERNEL_GS_BASE | SYSENTER_ESP | SYSENTER_EIP => {
                            assert!(canonical(value), "{number:#x} {value:#x}");
                        }
                        FMASK => assert_eq!(value >> 32, 0),
                        // No entry for a 32-bit call by the old way.
                        STAR => assert_eq!(value & 0xffff_ffff, 0),
                        SYSENTER_CS => assert_eq!(value, 0),
                        other => panic!("{other:#x} is written and this test does not know it"),
                    }
                }
            }
        }
    }

    #[test]
    fn every_register_is_written_once_and_read_back() {
        let mut fake = Fake::default();
        assert_eq!(apply(&mut fake, ENTRIES, PAGE_OF_CORE), Ok(()));
        assert_eq!(
            fake.writes,
            [
                STAR,
                LSTAR,
                CSTAR,
                FMASK,
                SYSENTER_CS,
                SYSENTER_ESP,
                SYSENTER_EIP,
                KERNEL_GS_BASE
            ]
        );
        assert_eq!(fake.registers[&LSTAR], ENTRIES.call);
        assert_eq!(fake.registers[&CSTAR], ENTRIES.call_32);
        assert_ne!(ENTRIES.call, ENTRIES.call_32);
        assert_eq!(fake.registers[&FMASK], FMASK_VALUE);
        assert_eq!(fake.registers[&STAR], STAR_VALUE);
        // SYSENTER has no segment, no stack and no entry.
        for closed in [SYSENTER_CS, SYSENTER_ESP, SYSENTER_EIP] {
            assert_eq!(fake.registers[&closed], 0);
        }
        assert_eq!(fake.registers[&KERNEL_GS_BASE], PAGE_OF_CORE);
    }

    #[test]
    fn a_register_that_does_not_take_its_value_stops_the_rest() {
        for (n, (stuck, _)) in list(ENTRIES, PAGE_OF_CORE).into_iter().enumerate() {
            let mut fake = Fake {
                stuck: Some(stuck),
                ..Fake::default()
            };
            assert_eq!(
                apply(&mut fake, ENTRIES, PAGE_OF_CORE),
                Err(Refused::Register(stuck, 0x5a5a))
            );
            assert_eq!(fake.writes.len(), n + 1, "{stuck:#x}");
        }
    }

    #[test]
    fn an_entry_outside_the_image_or_a_page_of_the_users_is_refused_before_any_write() {
        for (entries, page, bad) in [
            (
                Entries {
                    call: 0x40_0000,
                    ..ENTRIES
                },
                PAGE_OF_CORE,
                0x40_0000,
            ),
            (
                Entries {
                    call_32: IMAGE - 1,
                    ..ENTRIES
                },
                PAGE_OF_CORE,
                IMAGE - 1,
            ),
            (
                Entries {
                    call: IMAGE_END,
                    ..ENTRIES
                },
                PAGE_OF_CORE,
                IMAGE_END,
            ),
            (ENTRIES, 0x7fff_ffff_f000, 0x7fff_ffff_f000),
            (ENTRIES, PAGE_OF_CORE + 8, PAGE_OF_CORE + 8),
        ] {
            let mut fake = Fake::default();
            assert_eq!(apply(&mut fake, entries, page), Err(Refused::Address(bad)));
            assert!(fake.writes.is_empty());
        }
    }

    #[test]
    fn the_trap_page_has_one_call_at_its_place_and_nowhere_else() {
        let page = trap_page();
        assert_eq!(calls_in(&page).collect::<Vec<_>>(), [TRAP_PAGE_CALL]);
        let bytes: Vec<u8> = page.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert_eq!(bytes.len(), 4096);
        assert_eq!(&bytes[..3], &[0x0f, 0x05, 0xc3]);
        assert!(bytes[3..].iter().all(|b| *b == 0xcc));
        // The search finds a call wherever it begins, also across
        // two words.
        let mut planted = page;
        planted[5] = u64::from_le_bytes([0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0x0f]);
        planted[6] = u64::from_le_bytes([0x05, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc]);
        assert_eq!(calls_in(&planted).collect::<Vec<_>>(), [0, 47]);
    }
}
