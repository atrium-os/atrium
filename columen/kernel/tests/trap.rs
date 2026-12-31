//! What the kernel decides at an exception or interrupt, on frames
//! made by hand.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_hal::uart::Log;
use columen_hal::x86_64::descriptors::{
    debug, flag, Frame, KERNEL_CODE, KERNEL_DATA, USER_CODE, USER_DATA,
};
use columen_hal::x86_64::syscall::{CALL, CALL_32, FMASK_VALUE};
use columen_kernel::trap::{name, stop, Entry, Places, Told, Trapped};

/// An entry on a machine where no core stops and this one may.
fn trap(
    frame: &mut Frame,
    told: Told,
    places: Places,
    mask: impl FnOnce() -> u64,
    core: Option<u64>,
    log: &mut impl Log,
    loud: bool,
) -> Trapped {
    columen_kernel::trap::trap(frame, told, places, mask, core, log, loud, false, || true)
}

/// A frame with a different number in every word.
fn frame(vector: u64, cs: u16) -> Frame {
    Frame {
        r15: 0x15,
        r14: 0x14,
        r13: 0x13,
        r12: 0x12,
        r11: 0x11,
        r10: 0x10,
        r9: 0x9,
        r8: 0x8,
        rbp: 0xb9,
        rdi: 0xd1,
        rsi: 0x51,
        rdx: 0xd,
        rcx: 0xc,
        rbx: 0xb,
        rax: 0xa,
        vector,
        error: 0xe7,
        rip: 0xffff_ffff_8000_1234,
        cs: u64::from(cs),
        rflags: 0x2 | flag::TRAP | flag::INTERRUPTS | 1 << 6,
        rsp: 0xffff_fffe_c000_4f00,
        ss: u64::from(KERNEL_DATA),
    }
}

/// The addresses of the kernel's own that an entry is compared
/// with.
const PLACES: Places = Places {
    restore: 0xffff_ffff_8000_2222,
    refused: 0xffff_ffff_8000_2230,
    registers: [
        (0xffff_ffff_8000_2242, 0xffff_ffff_8000_2270),
        (0xffff_ffff_8000_2262, 0xffff_ffff_8000_2270),
    ],
    call: 0xffff_ffff_8000_3000,
    call_32: 0xffff_ffff_8000_3040,
    idle: 0xffff_ffff_8000_4002,
};

/// The mask register as the boot wrote it.
fn good() -> u64 {
    FMASK_VALUE
}

const STEP: Told = Told {
    debug: debug::STEP,
    address: 0,
};

fn at(vector: u64, rip: u64, cs: u16) -> Frame {
    let mut f = frame(vector, cs);
    f.rip = rip;
    f
}

/// An entry as the kernel is entered after the processor cleared the
/// flags the mask names: no trap flag, interrupts off.
fn masked(vector: u64, rip: u64, cs: u16) -> Frame {
    let mut f = at(vector, rip, cs);
    f.rflags &= !(flag::TRAP | flag::INTERRUPTS);
    f
}

/// A program that sets the trap flag and makes a call may be
/// reported at the first instruction of the call's entry, in kernel
/// mode, with the flag already cleared by the processor. That step
/// is gone on from and nothing changes; the kernel proper says
/// nothing of it.
#[test]
fn a_single_step_at_the_first_instruction_of_a_call_entry_goes_on() {
    for place in [PLACES.call, PLACES.call_32] {
        for loud in [false, true] {
            let entry = masked(1, place, KERNEL_CODE);
            let mut f = entry;
            let mut log = String::new();
            assert_eq!(
                trap(&mut f, STEP, PLACES, good, Some(0), &mut log, loud),
                Trapped::Return
            );
            assert_eq!(f, entry);
            if loud {
                assert_eq!(
                    log,
                    "columen: TEST single step at the first instruction of the call entry: going on\n"
                );
            } else {
                assert_eq!(log, "");
            }
        }
    }
}

/// The same step with the trap flag still set in the saved flags:
/// the processor did not clear it on the way in, so the register
/// that says which flags a call clears is not what the boot wrote,
/// and every instruction of the kernel would be stepped. That stops
/// (seen on a real processor with the flag left out of the mask).
#[test]
fn a_step_at_a_call_entry_with_the_trap_flag_still_set_stops() {
    for place in [PLACES.call, PLACES.call_32] {
        let mut f = at(1, place, KERNEL_CODE);
        assert_ne!(f.rflags & flag::TRAP, 0);
        let mut log = String::new();
        assert_eq!(
            trap(&mut f, STEP, PLACES, good, Some(0), &mut log, true),
            Trapped::Stop
        );
        assert_eq!(f, at(1, place, KERNEL_CODE));
        assert!(log.starts_with("columen: STOP kernel fault: vector 1 (debug)"));
        // It is the trap flag that says so and no other: with
        // interrupts off as well, as they are at a call's entry.
        let mut entry = at(1, place, KERNEL_CODE);
        entry.rflags &= !flag::INTERRUPTS;
        let mut f = entry;
        assert_eq!(
            trap(
                &mut f,
                STEP,
                PLACES,
                good,
                Some(0),
                &mut String::new(),
                false
            ),
            Trapped::Stop
        );
        assert_eq!(f, entry);
    }
}

/// A step anywhere else in the kernel is a bug of the kernel's,
/// which never sets the trap flag: one byte beside the entry, at
/// the other addresses the kernel knows, and anywhere.
/// The same step with nothing wrong in the saved flags, and a mask
/// register that is not what the boot wrote: the register is read
/// and compared whole, so a missing flag the saved words do not
/// show stops as well (review of step (c), after 76680f3).
#[test]
fn a_step_at_a_call_entry_under_another_mask_stops() {
    for place in [PLACES.call, PLACES.call_32] {
        for wrong in [
            0,
            FMASK_VALUE & !flag::TRAP,
            FMASK_VALUE & !flag::DIRECTION,
            FMASK_VALUE & !flag::INTERRUPTS,
            FMASK_VALUE | flag::IDENTIFICATION,
            FMASK_VALUE | 1 << 63,
        ] {
            let mut f = masked(1, place, KERNEL_CODE);
            let mut log = String::new();
            assert_eq!(
                trap(&mut f, STEP, PLACES, || wrong, Some(0), &mut log, true),
                Trapped::Stop,
                "{wrong:#x}"
            );
            assert_eq!(f, masked(1, place, KERNEL_CODE));
            assert!(log.starts_with("columen: STOP kernel fault: vector 1 (debug)"));
        }
    }
}

/// The register is read only for an entry that would be gone on
/// from: no entry from a program, no other kernel fault and no
/// step that stops for another reason asks for it.
#[test]
fn the_mask_register_is_read_only_for_a_step_that_would_go_on() {
    let never = || -> u64 { panic!("the mask register was read") };
    let mut log = String::new();
    for mut f in [
        at(CALL, 0x1000, USER_CODE),
        at(1, 0x1000, USER_CODE),
        at(14, 0x1000, USER_CODE),
        at(13, PLACES.restore, KERNEL_CODE),
        at(14, PLACES.call, KERNEL_CODE),
        masked(1, PLACES.call.wrapping_add(3), KERNEL_CODE),
    ] {
        let _ = trap(&mut f, STEP, PLACES, never, Some(0), &mut log, false);
    }
    let mut f = masked(1, PLACES.call, KERNEL_CODE);
    let both = Told {
        debug: debug::STEP | debug::BREAKPOINTS,
        address: 0,
    };
    assert_eq!(
        trap(&mut f, both, PLACES, never, Some(0), &mut log, false),
        Trapped::Stop
    );
    let mut f = masked(1, PLACES.call, KERNEL_CODE);
    assert_eq!(
        trap(&mut f, STEP, PLACES, never, None, &mut log, false),
        Trapped::Stop
    );
    // And it is read once for the one that does.
    let mut reads = 0;
    let mut f = masked(1, PLACES.call, KERNEL_CODE);
    assert_eq!(
        trap(
            &mut f,
            STEP,
            PLACES,
            || {
                reads += 1;
                FMASK_VALUE
            },
            Some(0),
            &mut log,
            false
        ),
        Trapped::Return
    );
    assert_eq!(reads, 1);
}

#[test]
fn a_single_step_anywhere_else_in_the_kernel_stops() {
    for rip in [
        PLACES.call + 1,
        PLACES.call - 1,
        PLACES.call + 3,
        PLACES.call_32 + 1,
        PLACES.restore,
        PLACES.refused,
        0xffff_ffff_8000_1234,
        0,
    ] {
        let mut f = masked(1, rip, KERNEL_CODE);
        let mut log = String::new();
        assert_eq!(
            trap(&mut f, STEP, PLACES, good, Some(0), &mut log, true),
            Trapped::Stop,
            "{rip:x}"
        );
        assert_eq!(f, masked(1, rip, KERNEL_CODE));
        assert!(log.starts_with("columen: STOP kernel fault: vector 1 (debug)"));
    }
    // At the entry itself, but not in the kernel's code segment:
    // nobody's entry, and not gone on from.
    for cs in [KERNEL_DATA, 0, 0x1b, 0x2b] {
        let mut f = masked(1, PLACES.call, cs);
        assert_eq!(
            trap(
                &mut f,
                STEP,
                PLACES,
                good,
                Some(0),
                &mut String::new(),
                false
            ),
            Trapped::Stop,
            "{cs:x}"
        );
        assert_eq!(f, masked(1, PLACES.call, cs));
    }
}

/// A debug exception that is anything but a step stops, at the call
/// entry too: `INT1` (no step reported), a breakpoint, a guarded
/// register, each alone and together with a step.
#[test]
fn a_debug_exception_that_is_not_only_a_step_stops() {
    for status in [
        0,
        1,
        2,
        4,
        8,
        debug::GUARDED,
        debug::TASK,
        debug::STEP | 1,
        debug::STEP | 8,
        debug::STEP | debug::GUARDED,
        debug::STEP | debug::TASK,
    ] {
        let mut f = masked(1, PLACES.call, KERNEL_CODE);
        let mut log = String::new();
        let told = Told {
            debug: status,
            address: 0,
        };
        assert_eq!(
            trap(&mut f, told, PLACES, good, Some(0), &mut log, false),
            Trapped::Stop,
            "{status:x}"
        );
        assert_eq!(f, masked(1, PLACES.call, KERNEL_CODE));
        assert!(log.starts_with("columen: STOP kernel fault: vector 1 (debug)"));
    }
}

/// Every other vector stops in kernel mode whatever the debug
/// register says and wherever it is, leaves the frame as it was,
/// and says which fault, where, and every register.
#[test]
fn every_other_fault_of_the_kernels_stops_with_the_registers_written_out() {
    for vector in (0..=257u64).filter(|v| *v != 1) {
        let mut f = frame(vector, KERNEL_CODE);
        let mut log = String::new();
        let told = Told {
            debug: debug::STEP,
            address: 0xdead_b000,
        };
        assert_eq!(
            trap(&mut f, told, PLACES, good, Some(0), &mut log, false),
            Trapped::Stop
        );
        assert_eq!(f, frame(vector, KERNEL_CODE), "vector {vector}");
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[0],
            format!(
                "columen: STOP {}: vector {vector} ({}), error 0xe7, at 0xffffffff80001234",
                if (32..256).contains(&vector) {
                    "an interrupt the kernel did not ask for"
                } else {
                    "kernel fault"
                },
                name(vector)
            )
        );
        assert_eq!(
            lines[1],
            "columen:   cs 0x8 ss 0x10 rflags 0x342 rsp 0xfffffffec0004f00 address 0xdeadb000 debug 0x4000"
        );
        assert_eq!(
            lines[2],
            "columen:   rax 0xa rbx 0xb rcx 0xc rdx 0xd rsi 0x51 rdi 0xd1 rbp 0xb9"
        );
        assert_eq!(
            lines[3],
            "columen:   r8 0x8 r9 0x9 r10 0x10 r11 0x11 r12 0x12 r13 0x13 r14 0x14 r15 0x15"
        );
        // Every vector but the one at the call entry stops there
        // too.
        let mut f = at(vector, PLACES.call, KERNEL_CODE);
        assert_eq!(
            trap(
                &mut f,
                told,
                PLACES,
                good,
                Some(0),
                &mut String::new(),
                false
            ),
            Trapped::Stop
        );
    }
    assert_eq!(name(6), "invalid opcode");
    assert_eq!(name(8), "double fault");
    assert_eq!(name(14), "page fault");
    assert_eq!(name(15), "reserved");
    assert_eq!(name(33), "interrupt");
    assert_eq!(name(CALL), "call");
    assert_eq!(name(CALL_32), "32-bit call");
    assert_eq!(name(258), "reserved");
}

/// An entry from a program is named and nothing is done to it: the
/// frame stays, nothing is written. A call is a call; a call from
/// 32-bit code is an instruction that is none; an exception is the
/// program's fault with the processor's error code, and the address
/// only for a page fault; anything from 32 on is an interrupt. The
/// step at a kernel address and the refused load mean nothing when
/// the entry is from a program.
#[test]
fn an_entry_from_a_program_is_named_and_left_as_it_was() {
    let told = Told {
        debug: debug::STEP,
        address: 0xdead_b000,
    };
    let fault = |vector, error, address| {
        Trapped::User(Entry::Fault {
            vector,
            error,
            address,
        })
    };
    let mut cases = vec![
        (CALL, PLACES.call, Trapped::User(Entry::Call)),
        (CALL_32, 0x40_0000, fault(6, 0, 0)),
        (1, PLACES.call, fault(1, 0xe7, 0)),
        (13, PLACES.restore, fault(13, 0xe7, 0)),
        (14, 0x40_0000, fault(14, 0xe7, 0xdead_b000)),
        (32, 0x40_0000, Trapped::User(Entry::Interrupt(32))),
        (255, 0x40_0000, Trapped::User(Entry::Interrupt(255))),
    ];
    for vector in (0..32u64).filter(|v| ![1, 2, 13, 14, 18].contains(v)) {
        cases.push((vector, 0x40_0000, fault(vector, 0xe7, 0)));
    }
    for (vector, rip, expected) in cases {
        let mut f = at(vector, rip, USER_CODE);
        f.ss = u64::from(USER_DATA);
        let before = f;
        let mut log = String::new();
        assert_eq!(
            trap(&mut f, told, PLACES, good, Some(0), &mut log, true),
            expected,
            "{vector}"
        );
        assert_eq!(f, before);
        assert_eq!(log, "");
    }
    // The machine's own two stop whoever ran, and a vector there is
    // none of stops.
    for vector in [2u64, 18, 258, u64::MAX] {
        let mut f = at(vector, 0x40_0000, USER_CODE);
        let mut log = String::new();
        assert_eq!(
            trap(&mut f, told, PLACES, good, Some(0), &mut log, false),
            Trapped::Stop,
            "{vector}"
        );
        assert!(log.starts_with("columen: STOP "), "{log}");
        assert_eq!(log.lines().count(), 4);
    }
    // A code segment that is neither the kernel's nor the user's
    // one is nobody's entry.
    for cs in [0u16, 0x10, 0x1b, 0x20, 0x2b, 0x0b] {
        let mut f = at(CALL, 0x40_0000, cs);
        assert_eq!(
            trap(
                &mut f,
                told,
                PLACES,
                good,
                Some(0),
                &mut String::new(),
                false
            ),
            Trapped::Stop
        );
    }
}

/// What a caller writes when it stops at an entry of a program's.
#[test]
fn stopping_says_why_and_every_register() {
    let mut log = String::new();
    stop(
        &frame(13, USER_CODE),
        STEP,
        &mut log,
        "entry from user mode before there is any",
    );
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(
        lines[0],
        "columen: STOP entry from user mode before there is any: vector 13 (general protection), error 0xe7, at 0xffffffff80001234"
    );
    assert!(lines[1].starts_with("columen:   cs 0x23 ss 0x10 rflags 0x342 "));
}

/// A register the processor refuses: a general protection fault in
/// kernel mode at the read or the write that may be refused. The
/// instruction pointer goes to where the access says "refused",
/// nothing is said and nothing else changes. Any other vector there,
/// the same vector one byte off or at the address gone on to, stop.
#[test]
fn a_refused_register_goes_on_where_the_access_says_so() {
    for (at_it, refused) in PLACES.registers {
        let mut f = at(13, at_it, KERNEL_CODE);
        let mut log = String::new();
        assert_eq!(
            trap(
                &mut f,
                Told::default(),
                PLACES,
                good,
                Some(0),
                &mut log,
                true
            ),
            Trapped::Return
        );
        assert_eq!(f, at(13, refused, KERNEL_CODE));
        assert_eq!(log, "");
        let stops = (0..=255u64)
            .filter(|v| *v != 13)
            .map(|v| (v, at_it, KERNEL_CODE))
            .chain([
                (13, at_it + 1, KERNEL_CODE),
                (13, at_it - 1, KERNEL_CODE),
                (13, refused, KERNEL_CODE),
                (13, at_it, KERNEL_DATA),
            ]);
        for (vector, rip, cs) in stops {
            let mut f = at(vector, rip, cs);
            let mut log = String::new();
            assert_eq!(
                trap(
                    &mut f,
                    Told::default(),
                    PLACES,
                    good,
                    Some(0),
                    &mut log,
                    true
                ),
                Trapped::Stop,
                "{vector} {rip:x} {cs:x}"
            );
        }
    }
}

/// One of the faults the kernel goes on from: a general protection
/// fault in kernel mode at the instruction that loads extended
/// registers. The instruction pointer goes to where the load says
/// "refused" and nothing else changes. Any other vector there, the
/// same vector one byte off or at the address gone on to, stop.
#[test]
fn a_refused_load_of_extended_registers_goes_on_where_the_load_says_so() {
    for loud in [false, true] {
        let mut f = at(13, PLACES.restore, KERNEL_CODE);
        let mut log = String::new();
        assert_eq!(
            trap(
                &mut f,
                Told::default(),
                PLACES,
                good,
                Some(0),
                &mut log,
                loud
            ),
            Trapped::Return
        );
        assert_eq!(f, at(13, PLACES.refused, KERNEL_CODE));
        assert_eq!(
            log,
            if loud {
                "columen: TEST the processor refused a saved state: going on without it\n"
            } else {
                ""
            }
        );
    }
    let stops = (0..=255u64)
        .filter(|v| *v != 13)
        .map(|v| (v, PLACES.restore, KERNEL_CODE))
        .chain([
            (13, PLACES.restore + 1, KERNEL_CODE),
            (13, PLACES.restore - 1, KERNEL_CODE),
            (13, PLACES.refused, KERNEL_CODE),
            (13, PLACES.call, KERNEL_CODE),
            (13, 0, KERNEL_CODE),
            // Not the kernel's code segment, and not the user's.
            (13, PLACES.restore, KERNEL_DATA),
        ]);
    for (vector, rip, cs) in stops {
        let mut f = at(vector, rip, cs);
        let mut log = String::new();
        let told = Told::default();
        assert_eq!(
            trap(&mut f, told, PLACES, good, Some(0), &mut log, false),
            Trapped::Stop,
            "vector {vector} at {rip:x}"
        );
        assert_eq!(f, at(vector, rip, cs));
        assert!(log.starts_with("columen: STOP "));
    }
}

/// The entry code names the core by the stack it runs on. An entry
/// on a stack that is no core's stops, whoever made it and whatever
/// it is: the two the kernel goes on from, and a program's.
#[test]
fn an_entry_on_a_stack_that_is_no_cores_stops() {
    let entries = [
        masked(1, PLACES.call, KERNEL_CODE),
        at(13, PLACES.restore, KERNEL_CODE),
        at(CALL, 0x40_0000, USER_CODE),
        at(14, 0x40_0000, USER_CODE),
        at(32, 0x40_0000, USER_CODE),
    ];
    for entry in entries {
        let mut f = entry;
        let mut log = String::new();
        assert_eq!(
            trap(&mut f, STEP, PLACES, good, None, &mut log, true),
            Trapped::Stop
        );
        assert_eq!(f, entry);
        assert!(
            log.starts_with("columen: STOP an entry on a stack that is no core's: vector "),
            "{log}"
        );
        // The same entry on a core's stack does not stop.
        assert_ne!(
            trap(
                &mut f,
                STEP,
                PLACES,
                good,
                Some(3),
                &mut String::new(),
                false
            ),
            Trapped::Stop
        );
    }
}

/// The one place in the kernel an interrupt returns to: the
/// instruction after the halt of a core that waits, with interrupts
/// on in what was saved. Another core's asking is said to have been
/// handled; an interrupt that went away is not; anything else there,
/// and both anywhere else in the kernel, stop.
#[test]
fn a_core_that_waits_is_asked_only_where_it_halted() {
    use columen_hal::x86_64::apic::SPURIOUS_VECTOR;
    use columen_hal::x86_64::SERVE_VECTOR;
    let (asks, gone) = (u64::from(SERVE_VECTOR), u64::from(SPURIOUS_VECTOR));
    let told = Told::default();
    let never = || -> u64 { panic!("the mask register is not asked for an interrupt") };
    let waiting = |vector: u64, rip: u64| {
        let mut f = at(vector, rip, KERNEL_CODE);
        f.rflags = 0x2 | flag::INTERRUPTS;
        f
    };
    // The old interrupt controllers are masked and can still raise
    // line 7 of each: passed over like the controller's own.
    for (vector, expected) in [
        (asks, Trapped::Asked),
        (gone, Trapped::Return),
        (0x27, Trapped::Return),
        (0x2f, Trapped::Return),
        // A device's interrupt at a vector for handlers: the core
        // goes back to where it waited, and what it does there asks
        // the interrupt controller which.
        (0x30, Trapped::Return),
        (0x7f, Trapped::Return),
        // And the IOMMUs' own.
        (0xb0, Trapped::Return),
        (0xaf, Trapped::Return),
        // The core's own timer, likewise: there it asks the
        // controller whether the timer fired.
        (0xf1, Trapped::Return),
    ] {
        let mut f = waiting(vector, PLACES.idle);
        let before = f;
        let mut log = String::new();
        assert_eq!(
            trap(&mut f, told, PLACES, never, Some(1), &mut log, true),
            expected
        );
        // Nothing is changed and nothing is said: the core goes on
        // where it was.
        assert_eq!(f, before);
        assert_eq!(log, "");
    }
    let stops = |f: &mut Frame, core: Option<u64>| {
        let mut log = String::new();
        assert_eq!(
            trap(f, told, PLACES, never, core, &mut log, false),
            Trapped::Stop
        );
        log
    };
    // Any other line of theirs is one that is not masked: a stop,
    // also where the core waits.
    // So is a vector above the handlers' that is not the kernel's.
    for vector in [0x20, 0x26, 0x28, 0x2e, 0xb1, 0xef, 0xf2, 0xfe] {
        let log = stops(&mut waiting(vector, PLACES.idle), Some(1));
        assert!(
            log.starts_with("columen: STOP an interrupt the kernel did not ask for"),
            "{log}"
        );
    }
    for vector in [asks, gone, 0x27, 0x2f, 0x30, 0xaf, 0xb0, 0xf1] {
        // At the halt itself, which is the byte before: an
        // interrupt is taken there only if they were on before the
        // core halted.
        let log = stops(&mut waiting(vector, PLACES.idle - 1), Some(1));
        assert!(
            log.starts_with("columen: STOP an interrupt the kernel did not ask for"),
            "{log}"
        );
        // Anywhere else in the kernel.
        for rip in [
            PLACES.idle + 1,
            PLACES.call,
            PLACES.restore,
            0xffff_ffff_8000_1234,
        ] {
            stops(&mut waiting(vector, rip), Some(1));
        }
        // With interrupts off in what was saved, it was not taken
        // where the core waits.
        let mut f = waiting(vector, PLACES.idle);
        f.rflags = 0x2;
        stops(&mut f, Some(1));
        // On a stack that is no core's.
        stops(&mut waiting(vector, PLACES.idle), None);
    }
    // Any other interrupt where the core waits: nothing asks for
    // one yet.
    for vector in [32u64, 0xb1, asks - 1, asks + 2, gone - 1] {
        let log = stops(&mut waiting(vector, PLACES.idle), Some(1));
        assert!(
            log.starts_with("columen: STOP an interrupt the kernel did not ask for"),
            "{vector}: {log}"
        );
    }
    // An exception there is the kernel's fault as anywhere.
    for vector in [0u64, 6, 13, 14] {
        let log = stops(&mut waiting(vector, PLACES.idle), Some(1));
        assert!(log.starts_with("columen: STOP kernel fault"), "{log}");
    }
    // From a program the same two vectors are the program's
    // interruption, whatever the address.
    let mut f = at(asks, PLACES.idle, USER_CODE);
    f.ss = u64::from(USER_DATA);
    assert_eq!(
        trap(
            &mut f,
            told,
            PLACES,
            never,
            Some(1),
            &mut String::new(),
            false
        ),
        Trapped::User(Entry::Interrupt(SERVE_VECTOR))
    );
}

/// With more than one core, one stop is one report: the interrupt
/// nothing holds back halts a core silently while another stops the
/// machine, and a core that would stop says nothing unless the stop
/// is its own.
#[test]
fn while_another_core_stops_the_machine_this_one_halts_and_says_nothing() {
    use columen_kernel::trap::trap as among;
    let told = Told::default();
    let never = || -> u64 { panic!("the mask register is not asked") };
    let claimed = || -> bool { panic!("nothing is claimed for another core's stop") };
    // The interrupt, wherever it found the core: in a program, in
    // the kernel, where it waits, on a stack that is no core's.
    let finds = [
        (at(2, 0x40_0000, USER_CODE), Some(1)),
        (at(2, 0xffff_ffff_8000_1234, KERNEL_CODE), Some(1)),
        (at(2, PLACES.idle, KERNEL_CODE), Some(0)),
        (at(2, PLACES.idle, KERNEL_CODE), None),
    ];
    for (found, core) in finds {
        let mut f = found;
        let mut log = String::new();
        assert_eq!(
            among(&mut f, told, PLACES, never, core, &mut log, true, true, claimed),
            Trapped::Halt
        );
        assert_eq!((f, log.as_str()), (found, ""));
        // With no stop claimed the same interrupt is the machine's
        // own, and stops it with a line.
        let mut log = String::new();
        let mut asked = 0;
        assert_eq!(
            among(
                &mut f,
                told,
                PLACES,
                never,
                core,
                &mut log,
                true,
                false,
                || {
                    asked += 1;
                    true
                }
            ),
            Trapped::Stop
        );
        assert_eq!(asked, 1);
        assert!(log.starts_with("columen: STOP "), "{log}");
    }
    // Every entry that stops asks for the stop first, once, and
    // writes nothing where it is not had.
    let stops = [
        (at(14, 0xffff_ffff_8000_1234, KERNEL_CODE), Some(1)),
        (at(13, PLACES.idle, KERNEL_CODE), Some(1)),
        (at(0x40, PLACES.call, KERNEL_CODE), Some(1)),
        (at(18, 0x40_0000, USER_CODE), Some(1)),
        (at(2, 0x40_0000, USER_CODE), Some(1)),
        (at(300, 0x40_0000, USER_CODE), Some(1)),
        (at(14, 0x40_0000, USER_CODE), None),
    ];
    for (found, core) in stops {
        for stopping in [false, true] {
            // The interrupt itself is the other core's word.
            if stopping && found.vector == 2 {
                continue;
            }
            let mut f = found;
            let mut log = String::new();
            let mut asked = 0;
            assert_eq!(
                among(
                    &mut f,
                    told,
                    PLACES,
                    never,
                    core,
                    &mut log,
                    true,
                    stopping,
                    || {
                        asked += 1;
                        false
                    }
                ),
                Trapped::Halt,
                "{found:?}"
            );
            assert_eq!((asked, log.as_str()), (1, ""), "{found:?}");
        }
    }
    // What does not stop asks for nothing.
    let mut f = at(14, 0x40_0000, USER_CODE);
    assert!(matches!(
        among(
            &mut f,
            told,
            PLACES,
            never,
            Some(1),
            &mut String::new(),
            true,
            true,
            claimed
        ),
        Trapped::User(_)
    ));
    let mut f = at(
        u64::from(columen_hal::x86_64::SERVE_VECTOR),
        PLACES.idle,
        KERNEL_CODE,
    );
    f.rflags = 0x2 | flag::INTERRUPTS;
    assert_eq!(
        among(
            &mut f,
            told,
            PLACES,
            never,
            Some(1),
            &mut String::new(),
            true,
            true,
            claimed
        ),
        Trapped::Asked
    );
}
