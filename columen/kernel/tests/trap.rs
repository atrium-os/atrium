//! What the kernel decides at an exception or interrupt, on frames
//! made by hand.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_hal::descriptors::{debug, flag, Frame, KERNEL_CODE, KERNEL_DATA, USER_CODE};
use columen_kernel::trap::{name, trap, Recover, Told, Trapped};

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

/// Where the one instruction is whose fault is gone on from, and
/// where the kernel goes on.
const RECOVER: Recover = Recover {
    at: 0xffff_ffff_8000_2222,
    to: 0xffff_ffff_8000_2230,
};

const STEP: Told = Told {
    debug: debug::STEP,
    address: 0,
};

/// The one entry that returns: a step in kernel mode that nobody in
/// the kernel asked for. Its flag goes and nothing else changes; the
/// kernel proper says nothing of it.
#[test]
fn a_single_step_in_kernel_mode_loses_its_flag_and_goes_on() {
    for loud in [false, true] {
        let mut f = frame(1, KERNEL_CODE);
        let mut log = String::new();
        assert_eq!(trap(&mut f, STEP, RECOVER, &mut log, loud), Trapped::Return);
        let mut expected = frame(1, KERNEL_CODE);
        expected.rflags &= !flag::TRAP;
        assert_eq!(f, expected);
        assert_ne!(f, frame(1, KERNEL_CODE));
        if loud {
            assert_eq!(
                log,
                "columen: TEST single step in kernel mode at 0xffffffff80001234: trap flag cleared, going on\n"
            );
        } else {
            assert_eq!(log, "");
        }
    }
}

/// A debug exception that is anything else stops: `INT1` (no step
/// reported), a breakpoint, a guarded register, each alone and
/// together with a step.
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
        let mut f = frame(1, KERNEL_CODE);
        let mut log = String::new();
        let told = Told {
            debug: status,
            address: 0,
        };
        assert_eq!(
            trap(&mut f, told, RECOVER, &mut log, false),
            Trapped::Stop,
            "{status:x}"
        );
        assert_eq!(f, frame(1, KERNEL_CODE));
        assert!(log.starts_with("columen: STOP kernel fault: vector 1 (debug)"));
    }
}

/// Every other vector stops in kernel mode whatever the debug
/// register says, leaves the frame as it was, and says which fault,
/// where, and every register.
#[test]
fn every_other_fault_of_the_kernels_stops_with_the_registers_written_out() {
    for vector in (0..=255u64).filter(|v| *v != 1) {
        let mut f = frame(vector, KERNEL_CODE);
        let mut log = String::new();
        let told = Told {
            debug: debug::STEP,
            address: 0xdead_b000,
        };
        assert_eq!(trap(&mut f, told, RECOVER, &mut log, false), Trapped::Stop);
        assert_eq!(f, frame(vector, KERNEL_CODE), "vector {vector}");
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[0],
            format!(
                "columen: STOP kernel fault: vector {vector} ({}), error 0xe7, at 0xffffffff80001234",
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
    }
    assert_eq!(name(6), "invalid opcode");
    assert_eq!(name(8), "double fault");
    assert_eq!(name(14), "page fault");
    assert_eq!(name(15), "reserved");
    assert_eq!(name(33), "interrupt");
}

/// There is no user mode yet: an entry that says it came from there
/// stops, a single step included, and says so.
#[test]
fn an_entry_from_user_mode_stops_while_there_is_none() {
    for vector in [1u64, 3, 13, 14, 32] {
        let mut f = frame(vector, USER_CODE);
        let mut log = String::new();
        assert_eq!(trap(&mut f, STEP, RECOVER, &mut log, true), Trapped::Stop);
        assert_eq!(f, frame(vector, USER_CODE));
        assert!(
            log.starts_with("columen: STOP entry from user mode before there is any: vector "),
            "{log}"
        );
    }
}

/// The one fault the kernel goes on from: a general protection
/// fault in kernel mode at the instruction that loads extended
/// registers. The instruction pointer goes to where the load says
/// "refused" and nothing else changes. Any other vector there, the
/// same vector one byte off or at the address gone on to, and the
/// same address in user mode all stop.
#[test]
fn a_refused_load_of_extended_registers_goes_on_where_the_load_says_so() {
    let at = |vector: u64, rip: u64, cs: u16| {
        let mut f = frame(vector, cs);
        f.rip = rip;
        f
    };
    for loud in [false, true] {
        let mut f = at(13, RECOVER.at, KERNEL_CODE);
        let mut log = String::new();
        assert_eq!(
            trap(&mut f, Told::default(), RECOVER, &mut log, loud),
            Trapped::Return
        );
        assert_eq!(f, at(13, RECOVER.to, KERNEL_CODE));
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
        .map(|v| (v, RECOVER.at, KERNEL_CODE))
        .chain([
            (13, RECOVER.at + 1, KERNEL_CODE),
            (13, RECOVER.at - 1, KERNEL_CODE),
            (13, RECOVER.to, KERNEL_CODE),
            (13, 0, KERNEL_CODE),
            (13, RECOVER.at, USER_CODE),
        ]);
    for (vector, rip, cs) in stops {
        let mut f = at(vector, rip, cs);
        let mut log = String::new();
        let told = Told::default();
        assert_eq!(
            trap(&mut f, told, RECOVER, &mut log, false),
            Trapped::Stop,
            "vector {vector} at {rip:x}"
        );
        assert_eq!(f, at(vector, rip, cs));
        assert!(log.starts_with("columen: STOP "));
    }
}
