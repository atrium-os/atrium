//! Levels of threads (kernel spec §8.3): whose a level is, who may
//! set it, that the highest ready thread of a core runs there, and
//! what goes on with a turn and what ends one.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};

use columen_model::{
    Accept, Error, JoinBroken, JoinOutcome, JoinRules, JoinStep, Joined, KernelCall as Call, Kind,
    ObjId, Rights, SlotAddr, SlotRef, State, FOREVER, MOST_LEVEL,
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

const DOOR: u16 = 13;
const CARD: u16 = 14;
const SPARE: u16 = 15;
const COPY: u16 = 16;
const BIG: u32 = 1_000_000;

fn control() -> SlotRef {
    S::sched_control_slot()
}

/// The world with an endpoint, a Reply object and a SchedContext to
/// spare, which has time on core 0.
fn wider() -> S {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Endpoint, 0, &[root(DOOR)]).unwrap();
    s.retype(u, Kind::Reply, 0, &[root(CARD)]).unwrap();
    s.retype(u, Kind::SchedContext, 0, &[root(SPARE)]).unwrap();
    s.configure_sched_on(control(), root(SPARE), true, 0)
        .unwrap();
    s.check().unwrap();
    s
}

/// B has no time and waits to receive: it runs on its callers'.
fn passive() -> S {
    let mut s = wider();
    let b = obj(&s, root(B));
    s.recv(b, root(DOOR), root(CARD), &[], Accept::ANY, BIG)
        .unwrap();
    s.unbind_sched(root(TIME_B)).unwrap();
    s.check().unwrap();
    s
}

fn set(sched: u16, level: u8, most: u8) -> Call {
    Call::SetSchedPriority {
        control: control(),
        sched: root(sched),
        level,
        most,
    }
}

/// A thread has the level and the most of its time: from the moment
/// it is bound, whenever they are changed, and none once that time is
/// gone (review finding C-P-2).
#[test]
fn a_thread_has_the_level_of_the_time_it_has() {
    let mut s = wider();
    let a = obj(&s, root(A));
    let of = |s: &S, sched: u16, level, most| {
        let mut s = s.clone();
        s.set_sched_priority(control(), root(sched), level, most)
            .unwrap();
        s.check().unwrap();
        s
    };
    assert_eq!(s.priority_of(a), Some((0, 0)));
    s = of(&s, TIME_A, 5, 9);
    assert_eq!(s.priority_of(a), Some((5, 9)));
    // Its reserve gives nothing while it has time of its own.
    s = of(&s, SPARE, 20, 30);
    s.set_reserve(root(A), Some(root(SPARE))).unwrap();
    s.check().unwrap();
    assert_eq!(s.priority_of(a), Some((5, 9)));
    s = of(&s, SPARE, 21, 31);
    assert_eq!(s.priority_of(a), Some((5, 9)));
    // Without that time it has its reserve's, and without either none.
    let mut only = s.clone();
    only.unbind_sched(root(TIME_A)).unwrap();
    only.check().unwrap();
    assert_eq!(only.priority_of(a), Some((21, 31)));
    only = of(&only, SPARE, 22, 32);
    assert_eq!(only.priority_of(a), Some((22, 32)));
    only.bind_sched(root(A), root(TIME_A)).unwrap_err();
    only.unbind_sched(root(SPARE)).unwrap();
    only.check().unwrap();
    assert_eq!(only.priority_of(a), Some((0, 0)));
    only.bind_sched(root(A), root(TIME_A)).unwrap();
    assert_eq!(only.priority_of(a), Some((5, 9)));
    // Of two the reserve goes: nothing changes, by a call or by its
    // last capability; and time that is destroyed leaves nothing.
    let mut both = s.clone();
    both.unbind_sched(root(SPARE)).unwrap();
    assert_eq!(both.priority_of(a), Some((5, 9)));
    let mut both = s.clone();
    both.delete(root(SPARE), BIG).unwrap();
    both.check().unwrap();
    assert_eq!(both.priority_of(a), Some((5, 9)));
    both.delete(root(TIME_A), BIG).unwrap();
    both.check().unwrap();
    assert_eq!(both.priority_of(a), Some((0, 0)));
}

/// A lend changes no level: the server keeps its own while it has its
/// caller's time, and a level given to that time meanwhile is the
/// caller's.
#[test]
fn a_lend_changes_no_level() {
    let mut s = passive();
    let [a, b, _] = ids(&s);
    s.set_sched_priority(control(), root(TIME_A), 5, 9).unwrap();
    s.set_sched_priority(control(), root(SPARE), 7, 7).unwrap();
    s.set_reserve(root(B), Some(root(SPARE))).unwrap();
    s.check().unwrap();
    assert_eq!(s.priority_of(b), Some((7, 7)));
    s.call(a, root(DOOR), &[], &[], Accept::ANY, BIG).unwrap();
    s.check().unwrap();
    assert_eq!(s.sched_of(b), Some(obj(&s, root(TIME_A))));
    assert_eq!(
        (s.priority_of(a), s.priority_of(b)),
        (Some((5, 9)), Some((7, 7)))
    );
    s.set_sched_priority(control(), root(TIME_A), 6, 8).unwrap();
    s.check().unwrap();
    assert_eq!(
        (s.priority_of(a), s.priority_of(b)),
        (Some((6, 8)), Some((7, 7)))
    );
    // Its reserve taken while it runs on the caller's time.
    let mut without = s.clone();
    without.unbind_sched(root(SPARE)).unwrap();
    without.check().unwrap();
    assert_eq!(without.priority_of(b), Some((0, 0)));
    s.reply(root(CARD), &[]).unwrap();
    s.check().unwrap();
    assert_eq!(
        (s.priority_of(a), s.priority_of(b)),
        (Some((6, 8)), Some((7, 7)))
    );
}

/// `Thread.SetPriority`: up to the most of the thread that is named
/// as the authority, and not of the one that calls; with the write
/// right on both; and the thread's own most is not changed by it
/// (review finding C-P-1).
#[test]
fn a_level_is_set_up_to_the_most_of_the_authority_that_is_named() {
    let mut s = wider();
    let [a, b, _] = ids(&s);
    s.set_sched_priority(control(), root(TIME_A), 1, 40)
        .unwrap();
    s.set_sched_priority(control(), root(TIME_B), 2, 10)
        .unwrap();
    let start = s.clone();
    s.set_priority(root(B), 40, root(A)).unwrap();
    assert_eq!(s.priority_of(b), Some((40, 10)));
    s.check().unwrap();
    s.set_priority(root(B), 0, root(B)).unwrap();
    assert_eq!(s.priority_of(b), Some((0, 10)));
    for (thread, level, authority, want) in [
        (B, 41, A, Error::NoRights),
        (B, 11, B, Error::NoRights),
        (A, 11, B, Error::NoRights),
        (B, MOST_LEVEL + 1, A, Error::BadArgument),
        (B, 1, TIME_A, Error::WrongKind),
        (TIME_B, 1, A, Error::WrongKind),
        (B, 1, COPY, Error::EmptySlot),
    ] {
        let mut s = start.clone();
        assert_eq!(
            s.set_priority(root(thread), level, root(authority)),
            Err(want)
        );
        assert!(s == start);
    }
    // To read a thread is not to act for it.
    let mut s = start.clone();
    s.copy(root(A), root(COPY), Rights::READ).unwrap();
    assert_eq!(s.set_priority(root(COPY), 1, root(A)), Err(Error::NoRights));
    assert_eq!(s.set_priority(root(B), 1, root(COPY)), Err(Error::NoRights));
    // Given again with time, the level is that time's.
    let mut s = start.clone();
    s.set_priority(root(A), 30, root(A)).unwrap();
    assert_eq!(s.priority_of(a), Some((30, 40)));
    s.set_sched_priority(control(), root(TIME_A), 3, 20)
        .unwrap();
    assert_eq!(s.priority_of(a), Some((3, 20)));
    // A level above the most, or that there is not; and who may.
    for (time, level, most, want) in [
        (TIME_A, 2, 1, Error::BadArgument),
        (TIME_A, 1, MOST_LEVEL + 1, Error::BadArgument),
        (A, 1, 1, Error::WrongKind),
    ] {
        let got = s.set_sched_priority(control(), root(time), level, most);
        assert_eq!(got, Err(want));
    }
    s.copy(root(TIME_A), root(COPY), Rights::READ).unwrap();
    let got = s.set_sched_priority(control(), root(COPY), 1, 1);
    assert_eq!(got, Err(Error::NoRights));
}

/// A higher thread takes the core there and then, the one it puts off
/// is next of its level, and one of the same level takes nothing.
#[test]
fn a_higher_thread_takes_the_core_and_the_one_put_off_keeps_its_turn() {
    // Three on core 0: C's time comes there.
    let mut s = world();
    s.configure_sched_on(control(), root(TIME_C), true, 0)
        .unwrap();
    let mut m = J::<2>::new(s, JoinRules::SPEC).with_queues();
    let [a, b, c] = ids(m.caps());
    step(&mut m, JoinStep::Take { core: 0 });
    assert_eq!(m.running(0), Some(a));
    // A waits, B runs, C is behind; B wakes A, which joins behind C.
    call(&mut m, 0, WAIT);
    call(&mut m, 0, SIGNAL);
    m.check().unwrap();
    assert_eq!(m.running(0), Some(b));
    assert_eq!(m.caps().head_of(0), Some(c));
    // A is raised: it runs now, and B before C when it stops.
    call(&mut m, 0, set(TIME_A, 3, 3));
    m.check().unwrap();
    assert_eq!(m.running(0), Some(a));
    assert_eq!(m.caps().head_of(0), Some(b));
    // Whoever is the highest runs on after giving its turn up.
    step(&mut m, JoinStep::Yield { core: 0 });
    assert_eq!(m.running(0), Some(a));
    call(&mut m, 0, WAIT);
    m.check().unwrap();
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(b), Some(c)));
    // Woken by a signal it takes the core from who made it.
    call(&mut m, 0, SIGNAL);
    m.check().unwrap();
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(a), Some(b)));
    // Put down to the others' level it goes on: nobody is above it.
    call(&mut m, 0, set(TIME_A, 0, 0));
    m.check().unwrap();
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(a), Some(b)));
    // And C raised in the queue passes B.
    call(&mut m, 0, set(TIME_B, 1, 1));
    m.check().unwrap();
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(b), Some(a)));
}

/// A thread of another core is told to go by the interrupt that wakes
/// an idle one; without it, it runs on below one that waits, and the
/// rule says so.
#[test]
fn a_core_that_runs_a_lower_thread_is_told_of_a_higher() {
    let mut m = started(JoinRules::SPEC);
    let [a, b, c] = ids(m.caps());
    call(&mut m, 1, set(TIME_B, 2, 2));
    m.check().unwrap();
    assert_eq!((m.running(0), m.is_told(0)), (Some(a), true));
    step(&mut m, JoinStep::Serve { core: 0 });
    m.check().unwrap();
    assert_eq!((m.running(0), m.is_told(0)), (Some(b), false));
    assert_eq!(m.running(1), Some(c));
    // One that runs and is put below another is told as well.
    call(&mut m, 1, set(TIME_A, 1, 1));
    assert!(!m.is_told(0));
    call(&mut m, 1, set(TIME_B, 0, 0));
    m.check().unwrap();
    assert!(m.is_told(0));
    // The interrupt that finds the reason gone changes nothing.
    call(&mut m, 1, set(TIME_A, 0, 0));
    step(&mut m, JoinStep::Serve { core: 0 });
    m.check().unwrap();
    assert_eq!((m.running(0), m.is_told(0)), (Some(b), false));

    let rules = JoinRules {
        tell_higher: false,
        ..JoinRules::SPEC
    };
    let mut m = started(rules);
    call(&mut m, 1, set(TIME_B, 2, 2));
    assert_eq!(m.check(), Err(JoinBroken::Outranked));
}

/// Time that is handed on keeps its turn: the server that gets it by
/// a call and the caller that gets it back run before the others of
/// their level. Between two that each have their own time nothing is
/// handed on, and each waits for its turn.
#[test]
fn a_call_that_lends_goes_on_with_the_turn_and_no_other_does() {
    let ask = Call::CallUntil {
        via: own(DOOR),
        deadline: FOREVER,
        budget: BIG,
        long: false,
    };
    let answer = Call::Reply {
        reply: root(CARD),
        item: None,
        long: false,
    };
    // C is on core 0 too, and waits for its turn.
    let mut s = passive();
    s.configure_sched_on(control(), root(TIME_C), true, 0)
        .unwrap();
    let mut m = J::<2>::new(s, JoinRules::SPEC).with_queues();
    let [a, b, c] = ids(m.caps());
    step(&mut m, JoinStep::Take { core: 0 });
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(a), Some(c)));
    call(&mut m, 0, ask);
    m.check().unwrap();
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(b), Some(c)));
    // A server that gives the turn up gives it up.
    let mut n = m.clone();
    step(&mut n, JoinStep::Yield { core: 0 });
    assert_eq!((n.running(0), n.caps().head_of(0)), (Some(c), Some(b)));
    call(&mut m, 0, answer);
    m.check().unwrap();
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(a), Some(c)));

    // The same with B on its own time.
    let mut s = wider();
    let b = obj(&s, root(B));
    s.recv(b, root(DOOR), root(CARD), &[], Accept::ANY, BIG)
        .unwrap();
    s.configure_sched_on(control(), root(TIME_C), true, 0)
        .unwrap();
    let mut m = J::<2>::new(s, JoinRules::SPEC).with_queues();
    step(&mut m, JoinStep::Take { core: 0 });
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(a), Some(c)));
    call(&mut m, 0, ask);
    m.check().unwrap();
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(c), Some(b)));
    step(&mut m, JoinStep::Yield { core: 0 });
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(b), Some(c)));
    call(&mut m, 0, answer);
    m.check().unwrap();
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(b), Some(c)));
}

/// A turn ends with the budget, also when the period ends with it and
/// the budget is whole again at once.
#[test]
fn a_turn_ends_with_the_budget() {
    let mut s = passive();
    s.configure_sched_on(control(), root(TIME_C), true, 0)
        .unwrap();
    s.configure_budget(control(), root(TIME_A), 10, 10, 0)
        .unwrap();
    let mut m = J::<2>::new(s, JoinRules::SPEC).with_queues();
    let [a, b, c] = ids(m.caps());
    step(&mut m, JoinStep::Take { core: 0 });
    assert_eq!(m.running(0), Some(a));
    step(&mut m, JoinStep::Advance { to: 10 });
    // The call that hands the time on is made as its budget ends.
    let ask = Call::CallUntil {
        via: own(DOOR),
        deadline: FOREVER,
        budget: BIG,
        long: false,
    };
    call(&mut m, 0, ask);
    m.check().unwrap();
    assert_eq!((m.running(0), m.caps().head_of(0)), (Some(c), Some(b)));
}

fn key<T: Hash>(t: &T) -> u64 {
    let mut h = DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

/// Every order of the steps below, to a depth: in every state each
/// core outside the kernel runs the highest that it could, or is about
/// to hear.
fn explore(rules: JoinRules, depth: usize) -> (usize, Option<JoinBroken>) {
    let mut steps = Vec::new();
    for core in 0..2 {
        steps.push(JoinStep::Halt { core });
        steps.push(JoinStep::Serve { core });
        steps.push(JoinStep::Yield { core });
        steps.push(JoinStep::Resume { core });
        for call in [
            WAIT,
            SIGNAL,
            Call::Suspend { thread: root(B) },
            Call::ResumeThread { thread: root(B) },
            Call::ConfigureOn {
                control: control(),
                sched: root(TIME_B),
                time: true,
                core: 1,
            },
            set(TIME_A, 0, 0),
            set(TIME_A, 2, 2),
            set(TIME_B, 1, 1),
            set(TIME_B, 3, 3),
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
fn no_order_of_levels_and_wakes_leaves_a_core_below_who_waits() {
    let (states, broken) = explore(JoinRules::SPEC, 6);
    assert_eq!(broken, None);
    assert!(states > 2000, "{states}");
    let rules = JoinRules {
        tell_higher: false,
        ..JoinRules::SPEC
    };
    assert_eq!(explore(rules, 5).1, Some(JoinBroken::Outranked));
}
