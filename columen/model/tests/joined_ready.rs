//! The queues of ready threads (kernel code design §4d, note S-1): a
//! thread that can run is running or in its core's queue, a core that
//! comes to run nothing takes its queue's head, and a core that
//! idles is told when its queue gains a thread, so that no wake-up
//! is lost (review finding C-S1-1).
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
    ObjId, Rights, SlotAddr, SlotRef, State, Wait,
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

fn obj(s: &S, r: SlotRef) -> ObjId {
    s.cap(r).unwrap().unwrap().obj
}

/// A and B have their time on core 0, C on core 1. Nothing runs yet.
fn world() -> S {
    let mut s = S::boot_with_sched(18).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Thread, 0, &[root(A), root(B), root(C)])
        .unwrap();
    let times = [root(TIME_A), root(TIME_B), root(TIME_C)];
    s.retype(u, Kind::SchedContext, 0, &times).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE), root(BARE)])
        .unwrap();
    s.retype(u, Kind::PageTable, 0, &[root(TABLE)]).unwrap();
    s.map_table(root(TABLE), root(SPACE)).unwrap();
    s.retype(u, Kind::Notification, 0, &[root(NTFN)]).unwrap();
    s.mint(root(NTFN), root(BELL), Rights::WRITE, 0x40).unwrap();
    for (thread, time, core) in [(A, TIME_A, 0), (B, TIME_B, 0), (C, TIME_C, 1)] {
        s.set_space(root(thread), root(SPACE)).unwrap();
        s.set_root(root(thread), S::ROOT_CNODE_SLOT, 0).unwrap();
        s.bind_sched(root(thread), root(time)).unwrap();
        s.configure_sched_on(S::sched_control_slot(), root(time), true, core)
            .unwrap();
        s.resume(root(thread)).unwrap();
    }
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

#[track_caller]
fn step<const K: usize>(m: &mut J<K>, step: JoinStep) -> JoinOutcome {
    m.step(step).unwrap()
}
#[track_caller]
fn call<const K: usize>(m: &mut J<K>, core: usize, call: Call) -> JoinOutcome {
    step(m, JoinStep::Call { core, call })
}

const WAIT: Call = Call::Wait { at: own(NTFN) };
const SIGNAL: Call = Call::Signal { via: root(BELL) };

/// Threads join the queue of the core their time is on, in the order
/// they became ready; each core takes its head, and a thread that
/// yields goes to the tail.
#[test]
fn a_core_takes_the_head_of_its_queue_and_a_yield_goes_to_the_tail() {
    let mut m = J::<2>::new(world(), JoinRules::SPEC).with_queues();
    let [a, b, c] = ids(m.caps());
    // Nothing is in a queue until the first step settles them.
    assert_eq!(m.check(), Err(JoinBroken::Unqueued));
    assert_eq!(
        m.step(JoinStep::Dispatch {
            core: 0,
            thread: root(A)
        }),
        Err(JoinError::NotEnabled)
    );
    step(&mut m, JoinStep::Take { core: 0 });
    m.check().unwrap();
    assert_eq!((m.running(0), m.running(1)), (Some(a), None));
    assert_eq!(m.caps().head_of(0), Some(b));
    assert_eq!(m.caps().head_of(1), Some(c));
    assert_eq!(m.caps().queued_on(a), None);
    step(&mut m, JoinStep::Take { core: 1 });
    assert_eq!(m.running(1), Some(c));
    assert_eq!(
        m.step(JoinStep::Take { core: 1 }),
        Err(JoinError::NotEnabled)
    );

    step(&mut m, JoinStep::Yield { core: 0 });
    m.check().unwrap();
    assert_eq!(m.running(0), Some(b));
    assert_eq!(m.caps().head_of(0), Some(a));
    // With nobody else in the queue the thread that yields runs on.
    step(&mut m, JoinStep::Yield { core: 1 });
    assert_eq!(m.running(1), Some(c));
    m.check().unwrap();
}

/// A thread that was stopped or lost its time before its trap has not
/// yielded, as it has made no call: it leaves the core for having been
/// stopped, and the core takes the next (review finding C-FW-1).
#[test]
fn a_thread_that_was_stopped_yields_nothing() {
    let sched = root(TIME_A);
    for stops in [Call::Suspend { thread: root(A) }, Call::Unbind { sched }] {
        let mut m = started(JoinRules::SPEC);
        let [a, b, _] = ids(m.caps());
        assert_eq!(m.running(0), Some(a));
        call(&mut m, 1, stops);
        assert_eq!(m.running(0), Some(a), "it runs until it is told");
        let went = step(&mut m, JoinStep::Yield { core: 0 });
        assert_eq!(went, JoinOutcome::Fault, "{stops:?}");
        assert_eq!(m.running(0), Some(b));
        assert_eq!(m.caps().queued_on(a), None);
        m.check().unwrap();
    }
}

/// A thread that waits leaves its core, which takes the next; with
/// none the core sets its idle word and halts. A signal from another
/// core puts the waiter in its queue and tells the core, which wakes
/// and runs it.
#[test]
fn a_core_with_nothing_to_run_halts_and_a_signal_from_another_core_wakes_it() {
    let mut m = started(JoinRules::SPEC);
    let [a, b, c] = ids(m.caps());
    assert_eq!(call(&mut m, 1, WAIT), JoinOutcome::Done);
    m.check().unwrap();
    assert!(matches!(m.caps().wait_of(c), Some(Wait::Notified { .. })));
    assert_eq!(m.running(1), None);
    assert!(m.is_idle(1) && !m.is_halted(1) && !m.is_told(1));
    // Its idle word is set and it has not halted: it takes no
    // interrupt and makes no call.
    assert_eq!(
        m.step(JoinStep::Serve { core: 1 }),
        Err(JoinError::NotEnabled)
    );
    assert_eq!(
        m.step(JoinStep::Take { core: 1 }),
        Err(JoinError::NotEnabled)
    );
    step(&mut m, JoinStep::Halt { core: 1 });
    assert!(m.is_halted(1));
    // Nothing is on its way: no interrupt ends the halt.
    assert_eq!(
        m.step(JoinStep::Serve { core: 1 }),
        Err(JoinError::NotEnabled)
    );

    assert_eq!(call(&mut m, 0, SIGNAL), JoinOutcome::Done);
    m.check().unwrap();
    assert_eq!(m.running(0), Some(a));
    assert_eq!(m.caps().head_of(1), Some(c));
    assert!(m.is_told(1));
    assert_eq!(m.caps().answer(c), Some(Ok(0x40)));
    step(&mut m, JoinStep::Serve { core: 1 });
    m.check().unwrap();
    assert_eq!(m.running(1), Some(c));
    assert!(!m.is_idle(1) && !m.is_told(1));
    // The answer went to its registers when it was put on the core.
    assert_eq!(m.caps().answer(c), None);
    let _ = b;
}

/// The signal comes between the idle word and the halt: the core is
/// told, the halt ends at once, and the thread runs (review finding
/// C-S1-1). Without the telling, or with an interrupt taken before
/// the halt, the core sleeps with a thread in its queue, and the
/// check says so.
#[test]
fn a_signal_between_the_idle_word_and_the_halt_is_not_lost() {
    let run = |rules: JoinRules| {
        let mut m = started(rules);
        assert_eq!(call(&mut m, 1, WAIT), JoinOutcome::Done);
        assert_eq!(call(&mut m, 0, SIGNAL), JoinOutcome::Done);
        let told = m.check();
        step(&mut m, JoinStep::Halt { core: 1 });
        (told, m)
    };
    let (told, mut m) = run(JoinRules::SPEC);
    told.unwrap();
    m.check().unwrap();
    let [_, _, c] = ids(m.caps());
    assert!(m.is_halted(1) && m.is_told(1));
    step(&mut m, JoinStep::Serve { core: 1 });
    assert_eq!(m.running(1), Some(c));
    m.check().unwrap();

    let (told, _) = run(JoinRules {
        tell_idle: false,
        ..JoinRules::SPEC
    });
    assert_eq!(told, Err(JoinBroken::LostWakeUp));
    let (told, m) = run(JoinRules {
        halt_pair: false,
        ..JoinRules::SPEC
    });
    told.unwrap();
    assert_eq!(m.check(), Err(JoinBroken::LostWakeUp));
    assert_eq!(
        m.clone().step(JoinStep::Serve { core: 1 }),
        Err(JoinError::NotEnabled)
    );
}

/// Threads that one call makes ready join their queue in the order
/// the call woke them, whatever the order of their objects: here the
/// thread made later waits first and is woken first.
#[test]
fn threads_woken_by_one_call_join_in_the_order_they_were_woken() {
    let mut s = world().with_ready_queues();
    // B then A get time again in one go: nothing runs, so the model
    // is asked directly.
    let control = S::sched_control_slot();
    for time in [TIME_A, TIME_B] {
        s.configure_sched(control, root(time), false).unwrap();
    }
    s.make_ready(|_| false, None).unwrap();
    let [a, b, c] = ids(&s);
    assert_eq!((s.head_of(0), s.head_of(1)), (None, Some(c)));
    for time in [TIME_B, TIME_A] {
        s.configure_sched(control, root(time), true).unwrap();
    }
    s.make_ready(|_| false, None).unwrap();
    assert_eq!(s.head_of(0), Some(b));
    assert!(s.turn_of(b).unwrap().1 < s.turn_of(a).unwrap().1);
    // The turns are counted from nought again each time.
    let mut turns = [a, b, c].map(|t| s.turn_of(t).unwrap().1);
    turns.sort_unstable();
    assert_eq!(turns, [0, 1, 2]);
}

/// Whatever takes a thread's ability to run takes it out of its
/// queue, and whatever gives it back puts it at the tail; a thread
/// whose time moves to another core moves to that core's queue.
#[test]
fn a_thread_is_in_a_queue_exactly_while_it_can_run_and_does_not() {
    let mut m = started(JoinRules::SPEC);
    let [a, b, c] = ids(m.caps());
    assert_eq!(m.caps().queued_on(b), Some(0));
    let control = S::sched_control_slot();
    for (out, back) in [
        (
            Call::Suspend { thread: root(B) },
            Call::ResumeThread { thread: root(B) },
        ),
        (
            Call::Configure {
                control,
                sched: root(TIME_B),
                time: false,
            },
            Call::Configure {
                control,
                sched: root(TIME_B),
                time: true,
            },
        ),
        (
            Call::Unbind {
                sched: root(TIME_B),
            },
            Call::BindSched {
                thread: root(B),
                sched: root(TIME_B),
            },
        ),
    ] {
        assert_eq!(call(&mut m, 0, out), JoinOutcome::Done, "{out:?}");
        m.check().unwrap();
        assert_eq!(m.caps().queued_on(b), None, "{out:?}");
        assert_eq!(call(&mut m, 0, back), JoinOutcome::Done, "{back:?}");
        m.check().unwrap();
        assert_eq!(m.caps().queued_on(b), Some(0), "{back:?}");
    }
    // Its time moves to core 1: so does it, behind nobody, and the
    // core that runs C is not told (it is not idle).
    let moved = Call::ConfigureOn {
        control,
        sched: root(TIME_B),
        time: true,
        core: 1,
    };
    assert_eq!(call(&mut m, 0, moved), JoinOutcome::Done);
    m.check().unwrap();
    assert_eq!(m.caps().queued_on(b), Some(1));
    assert_eq!((m.caps().head_of(0), m.caps().head_of(1)), (None, Some(b)));
    assert!(!m.is_told(1));
    assert_eq!((m.running(0), m.running(1)), (Some(a), Some(c)));
    step(&mut m, JoinStep::Yield { core: 1 });
    assert_eq!(m.running(1), Some(b));
    assert_eq!(m.caps().head_of(1), Some(c));
    m.check().unwrap();
}

/// A thread at the head of a queue with nowhere to run (an address
/// space with no top table) is stopped there, and the core looks at
/// the next.
#[test]
fn a_head_with_nowhere_to_run_is_stopped_and_the_next_is_taken() {
    let mut s = world();
    s.set_space(root(A), root(BARE)).unwrap();
    let mut m = J::<2>::new(s, JoinRules::SPEC).with_queues();
    let [a, b, _] = ids(m.caps());
    step(&mut m, JoinStep::Take { core: 0 });
    m.check().unwrap();
    assert_eq!(m.running(0), Some(b));
    assert!(!m.caps().can_run(a));
    assert_eq!(m.caps().queued_on(a), None);
}

/// A program lines up threads with nowhere to run: one look at the
/// queue stops two of them and no more, and the core looks again in
/// a step of its own (review finding C-S1-3). Unbounded, the check
/// says so.
#[test]
fn one_look_at_a_queue_stops_a_bounded_number_of_threads() {
    let world = || {
        let mut s = world();
        for thread in [A, B, C] {
            s.set_space(root(thread), root(BARE)).unwrap();
        }
        s.configure_sched_on(S::sched_control_slot(), root(TIME_C), true, 0)
            .unwrap();
        s
    };
    let mut m = J::<2>::new(world(), JoinRules::SPEC).with_queues();
    let [a, b, c] = ids(m.caps());
    step(&mut m, JoinStep::Take { core: 0 });
    m.check().unwrap();
    assert!(!m.caps().can_run(a) && !m.caps().can_run(b) && m.caps().can_run(c));
    assert_eq!(m.caps().head_of(0), Some(c));
    // It runs nothing and has not set its idle word: it looks again.
    assert!(m.running(0).is_none() && !m.is_idle(0));
    assert_eq!(
        m.step(JoinStep::Halt { core: 0 }),
        Err(JoinError::NotEnabled)
    );
    step(&mut m, JoinStep::Take { core: 0 });
    m.check().unwrap();
    assert!(!m.caps().can_run(c) && m.is_idle(0));

    let rules = JoinRules {
        bounded_take: false,
        ..JoinRules::SPEC
    };
    let mut m = J::<2>::new(world(), rules).with_queues();
    step(&mut m, JoinStep::Take { core: 0 });
    assert_eq!(m.check(), Err(JoinBroken::LongTake));
}

/// A thread whose time moves to another core while the core it last
/// ran on still has its registers: the new core cannot run it yet,
/// sets its idle word, and is told when the registers are let go
/// (review finding C-S1-2).
#[test]
fn a_thread_whose_registers_are_on_another_core_waits_for_them() {
    let mut s = world();
    // Only A can run, on core 0; a frame for a call that waits.
    s.suspend(root(B)).unwrap();
    s.suspend(root(C)).unwrap();
    let mut m = J::<2>::new(s, JoinRules::SPEC).with_queues();
    let [a, _, _] = ids(m.caps());
    step(&mut m, JoinStep::Take { core: 0 });
    step(&mut m, JoinStep::Take { core: 1 });
    step(&mut m, JoinStep::Halt { core: 1 });
    assert_eq!(m.running(0), Some(a));
    // The call that moves A's time is A's own: A keeps running on
    // core 0, since it is not in a queue.
    let moved = Call::ConfigureOn {
        control: S::sched_control_slot(),
        sched: root(TIME_A),
        time: true,
        core: 1,
    };
    assert_eq!(call(&mut m, 0, moved), JoinOutcome::Done);
    m.check().unwrap();
    assert_eq!(m.running(0), Some(a));
    assert!(!m.is_told(1));
    // It yields: now it is in core 1's queue, core 0 has nothing to
    // run and lets the registers go as it sets its idle word, and
    // core 1 is told.
    step(&mut m, JoinStep::Yield { core: 0 });
    m.check().unwrap();
    assert_eq!(m.caps().queued_on(a), Some(1));
    assert!(m.is_idle(0) && m.is_told(1));
    step(&mut m, JoinStep::Serve { core: 1 });
    assert_eq!(m.running(1), Some(a));
    m.check().unwrap();
}

fn key<T: Hash>(t: &T) -> u64 {
    let mut h = DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

/// Every order of the steps below from the started world, to a depth:
/// the rules of the queues hold in every state, and with the telling
/// off, or the halt not a pair, a state with a sleeping core and a
/// ready thread is reached.
fn explore(rules: JoinRules, depth: usize) -> (usize, Option<JoinBroken>) {
    let control = S::sched_control_slot();
    let mut steps = Vec::new();
    for core in 0..2 {
        steps.push(JoinStep::Halt { core });
        steps.push(JoinStep::Serve { core });
        steps.push(JoinStep::Yield { core });
        steps.push(JoinStep::Resume { core });
        for call in [
            WAIT,
            SIGNAL,
            Call::Suspend { thread: root(C) },
            Call::ResumeThread { thread: root(C) },
            Call::Suspend { thread: root(B) },
            Call::ResumeThread { thread: root(B) },
            Call::ConfigureOn {
                control,
                sched: root(TIME_B),
                time: true,
                core: 1,
            },
            Call::ConfigureOn {
                control,
                sched: root(TIME_B),
                time: true,
                core: 0,
            },
            Call::Configure {
                control,
                sched: root(TIME_A),
                time: false,
            },
            Call::Configure {
                control,
                sched: root(TIME_A),
                time: true,
            },
        ] {
            steps.push(JoinStep::Call { core, call });
        }
    }
    let first = started(rules);
    let mut seen = HashSet::from([key(&first)]);
    let mut level = vec![first];
    let mut told = [0u32; 3];
    for _ in 0..depth {
        let mut next = Vec::new();
        for m in &level {
            for step in &steps {
                let mut n = m.clone();
                if n.step(*step).is_err() {
                    continue;
                }
                if let Err(broken) = n.check() {
                    return (seen.len(), Some(broken));
                }
                if rules == JoinRules::SPEC {
                    for core in 0..2 {
                        let steps = n.hears_in(core);
                        assert!(steps.is_some(), "core {core} never hears, after {step:?}");
                        told[steps.unwrap()] += 1;
                    }
                }
                if seen.insert(key(&n)) {
                    next.push(n);
                }
            }
        }
        level = next;
    }
    assert!(rules != JoinRules::SPEC || told[1] > 0, "{told:?}");
    (seen.len(), None)
}

#[test]
fn no_order_of_waits_signals_and_stops_loses_a_wake_up() {
    let (states, broken) = explore(JoinRules::SPEC, 7);
    assert_eq!(broken, None);
    assert!(states > 2000, "{states}");
    let (_, broken) = explore(
        JoinRules {
            tell_idle: false,
            ..JoinRules::SPEC
        },
        7,
    );
    assert_eq!(broken, Some(JoinBroken::LostWakeUp));
    let (_, broken) = explore(
        JoinRules {
            halt_pair: false,
            ..JoinRules::SPEC
        },
        7,
    );
    assert_eq!(broken, Some(JoinBroken::LostWakeUp));
}

/// The first thread in a core's queue cannot be taken while another
/// core still has its registers, one that waits in a call of its own:
/// the core takes the next one, which waits for nothing. It used to
/// set its idle word with that one in its queue, and slept on when the
/// first was then stopped: nobody told it (review finding C-P-3).
#[test]
fn a_core_passes_over_a_thread_whose_registers_are_elsewhere() {
    let mut s = world();
    let control = S::sched_control_slot();
    // A on core 0, B on core 1 and stopped, C on core 2; a table in
    // a device's domain, for a call that waits for the IOMMU.
    let table = root(13);
    s.retype(S::BOOT_UNTYPED_SLOT, Kind::PageTable, 0, &[table])
        .unwrap();
    let domain = root(14);
    s.make_dma_domain(S::BOOT_UNTYPED_SLOT, S::iommu_control_slot(), domain)
        .unwrap();
    s.map_table(table, domain).unwrap();
    for (time, core) in [(TIME_B, 1), (TIME_C, 2)] {
        s.configure_sched_on(control, root(time), true, core)
            .unwrap();
    }
    s.suspend(root(B)).unwrap();
    let mut m = J::<3>::new(s, JoinRules::SPEC).with_queues();
    let [a, b, _] = ids(m.caps());
    for core in 0..3 {
        step(&mut m, JoinStep::Take { core });
    }
    step(&mut m, JoinStep::Halt { core: 1 });
    // A's time goes to core 1, and A waits in a call that the
    // IOMMU has yet to answer.
    let moved = Call::ConfigureOn {
        control,
        sched: root(TIME_A),
        time: true,
        core: 1,
    };
    assert_eq!(call(&mut m, 0, moved), JoinOutcome::Done);
    let unmap = Call::UnmapTable { table };
    assert_eq!(call(&mut m, 0, unmap), JoinOutcome::Waiting);
    // It is stopped there and started again: its registers stay on
    // core 0 for as long as that call waits.
    let stop = Call::Suspend { thread: root(A) };
    assert_eq!(call(&mut m, 2, stop), JoinOutcome::Waiting);
    for core in [0, 1, 2] {
        step(&mut m, JoinStep::Serve { core });
    }
    step(&mut m, JoinStep::Halt { core: 1 });
    step(&mut m, JoinStep::Resume { core: 2 });
    let start = |thread| Call::ResumeThread {
        thread: root(thread),
    };
    assert_eq!(call(&mut m, 2, start(A)), JoinOutcome::Done);
    m.check().unwrap();
    assert_eq!(m.caps().head_of(1), Some(a));
    assert_eq!(m.registers(0), Some(a));
    step(&mut m, JoinStep::Serve { core: 1 });
    assert!(m.is_idle(1));
    step(&mut m, JoinStep::Halt { core: 1 });
    // B joins behind it, and is taken; A keeps its place.
    assert_eq!(call(&mut m, 2, start(B)), JoinOutcome::Done);
    step(&mut m, JoinStep::Serve { core: 1 });
    m.check().unwrap();
    let slept = m.is_idle(1);
    if slept {
        step(&mut m, JoinStep::Halt { core: 1 });
    }
    assert_eq!(call(&mut m, 2, stop), JoinOutcome::Done);
    m.check().unwrap();
    assert!(!slept);
    assert_eq!(m.running(1), Some(b));
}
