//! Time among several cores (kernel spec §8.1): each core's timer is
//! set for the earliest deadline among the waits it keeps the time
//! of, the core that takes a wait with a deadline sets its own before
//! it leaves the kernel, a core that gains a deadline by another
//! core's call is told, and a halted core is woken by its timer.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};

use columen_model::{
    JoinBroken, JoinError, JoinOutcome, JoinRules, JoinStep, Joined, KernelCall as Call, Kind,
    ObjId, Rights, SlotAddr, SlotRef, State,
};

const CN: usize = 24;
type S = State<18, CN>;
type J<const K: usize> = Joined<18, CN, K>;

const fn slot(cnode: ObjId, index: u16) -> SlotRef {
    SlotRef { cnode, index }
}
const fn root(index: u16) -> SlotRef {
    slot(S::ROOT_CNODE, index)
}
const fn own(index: u16) -> SlotAddr {
    SlotAddr { via: None, index }
}
// The root CNode, which is every thread's root: three threads, their
// time, one address space with a table, a second without, and a
// notification with a capability that only signals.
const A: u16 = 2;
const B: u16 = 3;
const C: u16 = 4;
const TIME_A: u16 = 5;
const TIME_B: u16 = 6;
const TIME_C: u16 = 7;
const SPACE: u16 = 8;
const TABLE: u16 = 9;
const BARE: u16 = 10;
const NTFN: u16 = 11;
const BELL: u16 = 12;
const OTHER: u16 = 13;
const SPARE: u16 = 14;

fn obj(s: &S, r: SlotRef) -> ObjId {
    s.cap(r).unwrap().unwrap().obj
}

/// A and B have their time on core 0, C on core 1. Nothing runs yet.
fn world() -> S {
    let mut s = S::boot_with_sched(18).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Thread, 0, &[root(A), root(B), root(C)])
        .unwrap();
    let times = [root(TIME_A), root(TIME_B), root(TIME_C), root(SPARE)];
    s.retype(u, Kind::SchedContext, 0, &times).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE), root(BARE)])
        .unwrap();
    s.retype(u, Kind::PageTable, 0, &[root(TABLE)]).unwrap();
    s.map_table(root(TABLE), root(SPACE)).unwrap();
    s.retype(u, Kind::Notification, 0, &[root(NTFN), root(OTHER)])
        .unwrap();
    s.mint(root(NTFN), root(BELL), Rights::WRITE, 0x40).unwrap();
    for (thread, time, core) in [(A, TIME_A, 0), (B, TIME_B, 0), (C, TIME_C, 1)] {
        s.set_space(root(thread), root(SPACE)).unwrap();
        s.set_root(root(thread), S::ROOT_CNODE_SLOT, 0).unwrap();
        s.bind_sched(root(thread), root(time)).unwrap();
        s.configure_sched_on(S::sched_control_slot(), root(time), true, core)
            .unwrap();
        s.resume(root(thread)).unwrap();
    }
    // Time on core 1 that no thread has yet.
    s.configure_sched_on(S::sched_control_slot(), root(SPARE), true, 1)
        .unwrap();
    s.check().unwrap();
    s
}

fn ids(s: &S) -> [ObjId; 3] {
    [obj(s, root(A)), obj(s, root(B)), obj(s, root(C))]
}

fn started(rules: JoinRules) -> J<2> {
    let mut m = J::<2>::new(world(), rules).with_queues();
    step(&mut m, JoinStep::Take { core: 0 });
    step(&mut m, JoinStep::Take { core: 1 });
    m.check().unwrap();
    m
}

fn step<const K: usize>(m: &mut J<K>, step: JoinStep) -> JoinOutcome {
    m.step(step).unwrap()
}
fn call<const K: usize>(m: &mut J<K>, core: usize, call: Call) -> JoinOutcome {
    step(m, JoinStep::Call { core, call })
}

const SIGNAL: Call = Call::Signal { via: root(BELL) };
const fn wait(deadline: u64) -> Call {
    Call::WaitUntil {
        at: own(NTFN),
        deadline,
    }
}
/// The same on the second notification: one waits on each.
const fn wait_other(deadline: u64) -> Call {
    Call::WaitUntil {
        at: own(OTHER),
        deadline,
    }
}
fn b_to(core: u8) -> Call {
    Call::ConfigureOn {
        control: S::sched_control_slot(),
        sched: root(TIME_B),
        time: true,
        core,
    }
}
const NOT_NOW: Result<JoinOutcome, JoinError> = Err(JoinError::NotEnabled);

/// The core that takes a wait with a deadline leaves the kernel with
/// its timer set for it; the timer fires when the time has come and
/// not before, the wait ends, and the thread runs again.
#[test]
fn a_core_sets_its_timer_for_the_wait_it_took_and_the_timer_ends_the_wait() {
    let mut m = started(JoinRules::SPEC);
    let [a, b, _] = ids(m.caps());
    assert_eq!((m.armed(0), m.armed(1)), (None, None));
    call(&mut m, 0, wait(10));
    m.check().unwrap();
    assert_eq!((m.armed(0), m.armed(1)), (Some(10), None));
    assert_eq!(m.caps().deadline_of(a), Some(10));
    assert_eq!(m.running(0), Some(b));
    // B's deadline is earlier: the timer moves to it.
    call(&mut m, 0, wait_other(7));
    assert_eq!(m.armed(0), Some(7));
    assert!(m.is_idle(0));
    step(&mut m, JoinStep::Halt { core: 0 });
    m.check().unwrap();

    assert_eq!(m.step(JoinStep::Expire { core: 0 }), NOT_NOW);
    step(&mut m, JoinStep::Advance { to: 6 });
    assert_eq!(m.step(JoinStep::Expire { core: 0 }), NOT_NOW);
    assert_eq!(m.step(JoinStep::Advance { to: 5 }), NOT_NOW);
    step(&mut m, JoinStep::Advance { to: 8 });
    m.check().unwrap();
    assert_eq!(m.step(JoinStep::Expire { core: 1 }), NOT_NOW);
    // The timer ends the halt: B's wait is over, B runs, and the
    // timer is set for A's.
    step(&mut m, JoinStep::Expire { core: 0 });
    m.check().unwrap();
    assert_eq!(m.running(0), Some(b));
    assert_eq!(m.caps().deadline_of(b), None);
    assert_eq!(m.caps().wait_of(b), None);
    assert_eq!(m.armed(0), Some(10));
    assert_eq!(m.step(JoinStep::Expire { core: 0 }), NOT_NOW);
    step(&mut m, JoinStep::Advance { to: 10 });
    step(&mut m, JoinStep::Expire { core: 0 });
    m.check().unwrap();
    assert_eq!(m.caps().wait_of(a), None);
    assert_eq!(m.caps().queued_on(a), Some(0));
    assert_eq!(m.armed(0), None);
}

/// A signal ends the wait and its deadline. The timer may stay set
/// for it: it fires, finds nothing, and is set for what is left.
#[test]
fn a_timer_left_set_for_a_wait_that_ended_fires_for_nothing() {
    let mut m = started(JoinRules::SPEC);
    let [a, ..] = ids(m.caps());
    call(&mut m, 0, wait(10));
    // From the other core: core 0's timer is not this core's to set.
    call(&mut m, 1, SIGNAL);
    m.check().unwrap();
    assert_eq!(m.caps().deadline_of(a), None);
    assert_eq!(m.armed(0), Some(10));
    step(&mut m, JoinStep::Advance { to: 11 });
    step(&mut m, JoinStep::Expire { core: 0 });
    m.check().unwrap();
    assert_eq!(m.armed(0), None);
    assert_eq!(m.caps().queued_on(a), Some(0));
}

/// The timer's interrupt is not taken between the idle word and the
/// halt, and it ends the halt.
#[test]
fn a_timer_is_not_taken_between_the_idle_word_and_the_halt() {
    let mut m = started(JoinRules::SPEC);
    let [_, _, c] = ids(m.caps());
    call(&mut m, 1, wait(3));
    assert!(m.is_idle(1));
    step(&mut m, JoinStep::Advance { to: 3 });
    assert_eq!(m.step(JoinStep::Expire { core: 1 }), NOT_NOW);
    step(&mut m, JoinStep::Halt { core: 1 });
    step(&mut m, JoinStep::Expire { core: 1 });
    m.check().unwrap();
    assert_eq!(m.running(1), Some(c));
    assert!(!m.is_idle(1));
}

/// The time of a thread that waits with a deadline is moved to
/// another core: that core keeps the deadline from then on, is told,
/// and sets its timer when it hears. Without the telling nobody
/// keeps the deadline.
#[test]
fn a_core_that_gains_a_deadline_by_another_cores_call_is_told() {
    for tell_timer in [true, false] {
        let rules = JoinRules {
            tell_timer,
            ..JoinRules::SPEC
        };
        let mut m = started(rules);
        let [a, b, _] = ids(m.caps());
        step(&mut m, JoinStep::Yield { core: 0 });
        call(&mut m, 0, wait_other(9));
        assert_eq!(m.running(0), Some(a));
        assert_eq!(m.caps().timer_core(b), Some(0));
        assert_eq!(m.armed(0), Some(9));
        // The core that moves B's time to itself sets its own timer.
        call(&mut m, 1, b_to(1));
        m.check().unwrap();
        assert_eq!(m.caps().timer_core(b), Some(1));
        assert_eq!(m.armed(1), Some(9));
        // Core 0 has been in the kernel since, and keeps no deadline.
        call(&mut m, 0, wait(0));
        assert_eq!(m.armed(0), None);
        // Moved back by the other core: core 0 has to be told.
        call(&mut m, 1, b_to(0));
        assert_eq!(m.caps().timer_core(b), Some(0));
        assert_eq!(m.armed(0), None);
        if !tell_timer {
            assert_eq!(m.check(), Err(JoinBroken::LostDeadline));
            continue;
        }
        m.check().unwrap();
        assert!(m.is_retimed(0));
        step(&mut m, JoinStep::Retime { core: 0 });
        m.check().unwrap();
        assert_eq!(m.armed(0), Some(9));
        assert!(!m.is_retimed(0));
        assert_eq!(m.step(JoinStep::Retime { core: 0 }), NOT_NOW);
        step(&mut m, JoinStep::Advance { to: 9 });
        step(&mut m, JoinStep::Expire { core: 0 });
        m.check().unwrap();
        assert_eq!(m.caps().wait_of(b), None);
        assert_eq!(m.caps().queued_on(b), Some(0));
    }
}

/// A thread that waits with a deadline loses its time and is given
/// time that is on another core: the deadline stays where it was
/// until then, moves with the binding, and the core it moves to is
/// told (review finding C-T-3).
#[test]
fn a_waiting_thread_given_time_on_another_core_takes_its_deadline_there() {
    for tell_timer in [true, false] {
        let rules = JoinRules {
            tell_timer,
            ..JoinRules::SPEC
        };
        let mut m = started(rules);
        let [_, b, _] = ids(m.caps());
        step(&mut m, JoinStep::Yield { core: 0 });
        call(&mut m, 0, wait_other(9));
        call(
            &mut m,
            0,
            Call::Unbind {
                sched: root(TIME_B),
            },
        );
        m.check().unwrap();
        assert_eq!(m.caps().timer_core(b), Some(0));
        assert_eq!((m.armed(0), m.armed(1)), (Some(9), None));
        call(
            &mut m,
            0,
            Call::BindSched {
                thread: root(B),
                sched: root(SPARE),
            },
        );
        assert_eq!(m.caps().timer_core(b), Some(1));
        // Its own timer has nothing left to be set for.
        assert_eq!((m.armed(0), m.armed(1)), (None, None));
        if !tell_timer {
            assert_eq!(m.check(), Err(JoinBroken::LostDeadline));
            continue;
        }
        m.check().unwrap();
        assert!(m.is_retimed(1));
        step(&mut m, JoinStep::Retime { core: 1 });
        assert_eq!(m.armed(1), Some(9));
        step(&mut m, JoinStep::Advance { to: 9 });
        step(&mut m, JoinStep::Expire { core: 1 });
        m.check().unwrap();
        assert_eq!(m.caps().wait_of(b), None);
        assert_eq!(m.caps().queued_on(b), Some(1));
        assert_eq!(m.armed(1), None);
    }
}

/// A core that left the kernel without setting its timer has lost
/// the deadline of the wait it took.
#[test]
fn a_core_that_does_not_set_its_own_timer_loses_the_deadline() {
    let rules = JoinRules {
        arm_own: false,
        ..JoinRules::SPEC
    };
    let mut m = started(rules);
    call(&mut m, 0, wait(10));
    assert_eq!(m.check(), Err(JoinBroken::LostDeadline));
}

fn key<T: Hash>(t: &T) -> u64 {
    let mut h = DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

/// Every order of the steps below from the started world, to a depth.
/// Returns the states seen, the first rule broken, and whether a wait
/// was seen to end by its timer on a core other than the one that
/// took it.
fn explore(rules: JoinRules, depth: usize) -> (usize, Option<JoinBroken>, bool) {
    let mut steps = Vec::new();
    for to in [2, 4, 6] {
        steps.push(JoinStep::Advance { to });
    }
    for core in 0..2 {
        steps.push(JoinStep::Halt { core });
        steps.push(JoinStep::Expire { core });
        steps.push(JoinStep::Retime { core });
        steps.push(JoinStep::Yield { core });
        for call in [
            wait(3),
            wait_other(5),
            wait(0),
            Call::Wait { at: own(NTFN) },
            SIGNAL,
            b_to(0),
            b_to(1),
            Call::Unbind {
                sched: root(TIME_B),
            },
            Call::BindSched {
                thread: root(B),
                sched: root(SPARE),
            },
            Call::BindSched {
                thread: root(B),
                sched: root(TIME_B),
            },
            Call::Suspend { thread: root(B) },
            Call::ResumeThread { thread: root(B) },
        ] {
            steps.push(JoinStep::Call { core, call });
        }
    }
    let first = started(rules);
    let [_, b, _] = ids(first.caps());
    let mut seen = HashSet::from([key(&first)]);
    let mut level = vec![first];
    let mut moved = false;
    for _ in 0..depth {
        let mut next = Vec::new();
        for m in &level {
            for step in &steps {
                let mut n = m.clone();
                if n.step(*step).is_err() {
                    continue;
                }
                if let Err(broken) = n.check() {
                    return (seen.len(), Some(broken), moved);
                }
                // A timer that has fired is set for the earliest
                // deadline its core keeps, or for none: it does not
                // go on firing for waits that are over.
                if let JoinStep::Expire { core } = *step {
                    let keeps = n.caps().timer_of(u8::try_from(core).unwrap());
                    assert_eq!(n.armed(core), keeps, "after a look");
                }
                let ended = m.caps().deadline_of(b).is_some() && n.caps().deadline_of(b).is_none();
                moved |= ended && *step == (JoinStep::Expire { core: 1 });
                if seen.insert(key(&n)) {
                    next.push(n);
                }
            }
        }
        level = next;
    }
    (seen.len(), None, moved)
}

#[test]
fn no_order_of_waits_moves_and_time_loses_a_deadline() {
    let (states, broken, moved) = explore(JoinRules::SPEC, 7);
    assert_eq!(broken, None);
    assert!(states > 2000, "{states}");
    assert!(moved, "no wait ended on the core its time was moved to");
    for rules in [
        JoinRules {
            tell_timer: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            arm_own: false,
            ..JoinRules::SPEC
        },
    ] {
        let (_, broken, _) = explore(rules, 7);
        assert_eq!(broken, Some(JoinBroken::LostDeadline));
    }
}
