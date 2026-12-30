//! Budgets among several cores (kernel spec §8.2): a core takes what
//! its thread ran from the thread's budget whenever it is in the
//! kernel, its timer is set for the end of that budget, a thread
//! whose budget ended leaves the core, and other words for a budget
//! reach the core that runs the thread before the call is over.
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

/// A and B have their time on core 0, C on core 1, each without an
/// end until a test says otherwise. Nothing runs yet.
fn world(budgets: &[(u16, u64, u64, u8)]) -> S {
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
    let control = S::sched_control_slot();
    for (thread, time, core) in [(A, TIME_A, 0), (B, TIME_B, 0), (C, TIME_C, 1)] {
        s.set_space(root(thread), root(SPACE)).unwrap();
        s.set_root(root(thread), S::ROOT_CNODE_SLOT, 0).unwrap();
        s.bind_sched(root(thread), root(time)).unwrap();
        s.configure_sched_on(control, root(time), true, core)
            .unwrap();
        s.resume(root(thread)).unwrap();
    }
    for (time, budget, period, core) in budgets {
        s.configure_budget(control, root(*time), *budget, *period, *core)
            .unwrap();
    }
    s.check().unwrap();
    s
}

fn ids(s: &S) -> [ObjId; 3] {
    [obj(s, root(A)), obj(s, root(B)), obj(s, root(C))]
}

fn started(budgets: &[(u16, u64, u64, u8)], rules: JoinRules) -> J<2> {
    let mut m = J::<2>::new(world(budgets), rules).with_queues();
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
fn to<const K: usize>(m: &mut J<K>, to: u64) {
    step(m, JoinStep::Advance { to });
}

const SIGNAL: Call = Call::Signal { via: root(BELL) };
const fn wait(deadline: u64) -> Call {
    Call::WaitUntil {
        at: own(NTFN),
        deadline,
    }
}
fn budget(sched: u16, budget: u64, period: u64, core: u8) -> Call {
    Call::ConfigureBudget {
        control: S::sched_control_slot(),
        sched: root(sched),
        budget,
        period,
        core,
    }
}
const NOT_NOW: Result<JoinOutcome, JoinError> = Err(JoinError::NotEnabled);

/// Two threads of one core whose budget is their period take turns:
/// the timer is set for the end of the budget of the one that runs,
/// fires there and not before, and that one joins the tail of the
/// queue with its budget whole.
#[test]
fn threads_whose_budget_is_their_period_take_turns_by_the_timer() {
    let mut m = started(&[(TIME_A, 10, 10, 0), (TIME_B, 10, 10, 0)], JoinRules::SPEC);
    let [a, b, _] = ids(m.caps());
    assert_eq!(m.running(0), Some(a));
    assert_eq!((m.armed(0), m.armed(1)), (Some(10), None));
    to(&mut m, 9);
    assert_eq!(m.step(JoinStep::Expire { core: 0 }), NOT_NOW);
    to(&mut m, 10);
    step(&mut m, JoinStep::Expire { core: 0 });
    m.check().unwrap();
    assert_eq!(m.running(0), Some(b));
    assert_eq!(m.caps().queued_on(a), Some(0));
    assert_eq!(m.caps().left_of(obj(m.caps(), root(TIME_A))), Some(10));
    assert_eq!(m.armed(0), Some(20));
    // The timer comes late: the next budget is counted from where
    // the thread began to run, and ends at once.
    to(&mut m, 23);
    step(&mut m, JoinStep::Expire { core: 0 });
    m.check().unwrap();
    assert_eq!(m.running(0), Some(a));
    assert_eq!(m.armed(0), Some(33));
}

/// A thread pays for its own calls as it makes them, and one whose
/// budget has ended by the time it is in the kernel leaves the core
/// there, timer or no timer.
#[test]
fn a_thread_is_charged_at_its_own_calls_and_leaves_when_nothing_is_left() {
    let mut m = started(&[(TIME_A, 4, 10, 0)], JoinRules::SPEC);
    let [a, b, _] = ids(m.caps());
    let time = obj(m.caps(), root(TIME_A));
    assert_eq!(m.armed(0), Some(4));
    to(&mut m, 3);
    call(&mut m, 0, SIGNAL);
    m.check().unwrap();
    assert_eq!(m.caps().left_of(time), Some(1));
    assert_eq!((m.running(0), m.armed(0)), (Some(a), Some(4)));
    to(&mut m, 6);
    call(&mut m, 0, SIGNAL);
    m.check().unwrap();
    // Out of time until its period ends, at 10: B runs, which has
    // time without an end, and the timer is set for A's budget.
    assert_eq!(m.running(0), Some(b));
    assert!(!m.caps().can_run(a));
    assert_eq!(m.caps().queued_on(a), None);
    assert_eq!(m.caps().filled_at(time), Some(10));
    assert_eq!(m.armed(0), Some(10));
    to(&mut m, 10);
    step(&mut m, JoinStep::Expire { core: 0 });
    m.check().unwrap();
    // It ran two counts too long, which come off this budget.
    assert_eq!(m.caps().left_of(time), Some(2));
    assert_eq!(m.caps().queued_on(a), Some(0));
    assert_eq!((m.running(0), m.armed(0)), (Some(b), None));
    // A's next period starts when it runs again, at 15.
    to(&mut m, 15);
    step(&mut m, JoinStep::Yield { core: 0 });
    m.check().unwrap();
    assert_eq!((m.running(0), m.armed(0)), (Some(a), Some(17)));
}

/// What a thread ran is charged to that thread, also by the call in
/// which it hands the core to another: never to the thread the core
/// has taken by the end of the step (review of the budget model, a).
#[test]
fn a_thread_that_hands_the_core_over_is_charged_and_the_next_is_not() {
    let mut m = started(&[(TIME_A, 4, 10, 0), (TIME_B, 6, 10, 0)], JoinRules::SPEC);
    let [a, b, _] = ids(m.caps());
    let (time_a, time_b) = (obj(m.caps(), root(TIME_A)), obj(m.caps(), root(TIME_B)));
    to(&mut m, 3);
    step(&mut m, JoinStep::Yield { core: 0 });
    m.check().unwrap();
    assert_eq!(m.running(0), Some(b));
    assert_eq!(m.caps().left_of(time_a), Some(1));
    assert_eq!(m.caps().left_of(time_b), Some(6));
    assert_eq!(m.armed(0), Some(9));
    to(&mut m, 5);
    step(&mut m, JoinStep::Yield { core: 0 });
    m.check().unwrap();
    assert_eq!(m.running(0), Some(a));
    assert_eq!(m.caps().left_of(time_a), Some(1));
    assert_eq!(m.caps().left_of(time_b), Some(4));
    assert_eq!(m.armed(0), Some(6));
}

/// What a thread ran is taken from the SchedContext it ran on,
/// whatever it is bound to when its core counts: unbinding a thread
/// from its time while it runs, and binding it again, does not let it
/// run for nothing.
#[test]
fn a_thread_unbound_from_its_time_while_it_runs_has_paid_for_what_it_ran() {
    let mut m = started(&[(TIME_C, 4, 10, 1)], JoinRules::SPEC);
    let [_, _, c] = ids(m.caps());
    let time = obj(m.caps(), root(TIME_C));
    assert_eq!((m.running(1), m.armed(1)), (Some(c), Some(4)));
    to(&mut m, 3);
    let unbind = Call::Unbind {
        sched: root(TIME_C),
    };
    assert_eq!(call(&mut m, 0, unbind), JoinOutcome::Waiting);
    m.check().unwrap();
    step(&mut m, JoinStep::Serve { core: 1 });
    m.check().unwrap();
    assert_eq!(m.running(1), None);
    assert_eq!(m.caps().left_of(time), Some(1));
    assert_eq!(
        step(&mut m, JoinStep::Resume { core: 0 }),
        JoinOutcome::Done
    );
    let bind = Call::BindSched {
        thread: root(C),
        sched: root(TIME_C),
    };
    assert_eq!(call(&mut m, 0, bind), JoinOutcome::Done);
    m.check().unwrap();
    step(&mut m, JoinStep::Halt { core: 1 });
    step(&mut m, JoinStep::Serve { core: 1 });
    m.check().unwrap();
    // One count of its period is left, and the timer is set for it.
    assert_eq!((m.running(1), m.armed(1)), (Some(c), Some(4)));
    assert_eq!(m.caps().left_of(time), Some(1));
}

/// Two cores that count on one SchedContext: it was unbound from a
/// thread that still ran, bound to another, and put on another core,
/// before the first core had heard. Each runs its thread for what it
/// last knew was left and no longer, so twice the budget is the most
/// that is run in the period (review of the kernel's budgets, d).
#[test]
fn two_cores_that_count_on_one_context_run_two_budgets_at_most() {
    type S4 = State<20, CN>;
    const D: u16 = 15;
    let at = |index: u16| SlotRef {
        cnode: S4::ROOT_CNODE,
        index,
    };
    let mut s = S4::boot_with_sched(18).unwrap();
    let u = S4::BOOT_UNTYPED_SLOT;
    let control = S4::sched_control_slot();
    let threads = [at(A), at(B), at(C), at(D)];
    s.retype(u, Kind::Thread, 0, &threads).unwrap();
    let times = [at(TIME_A), at(TIME_B), at(TIME_C)];
    s.retype(u, Kind::SchedContext, 0, &times).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[at(SPACE)]).unwrap();
    s.retype(u, Kind::PageTable, 0, &[at(TABLE)]).unwrap();
    s.map_table(at(TABLE), at(SPACE)).unwrap();
    s.retype(u, Kind::Notification, 0, &[at(NTFN)]).unwrap();
    for thread in threads {
        s.set_space(thread, at(SPACE)).unwrap();
        s.set_root(thread, S4::ROOT_CNODE_SLOT, 0).unwrap();
        s.resume(thread).unwrap();
    }
    for (thread, time, core) in [(A, TIME_A, 0), (B, TIME_B, 2), (C, TIME_C, 1)] {
        s.bind_sched(at(thread), at(time)).unwrap();
        s.configure_sched_on(control, at(time), true, core).unwrap();
    }
    s.configure_budget(control, at(TIME_C), 4, 20, 1).unwrap();
    let id = |s: &S4, r: SlotRef| s.cap(r).unwrap().unwrap().obj;
    let (c, d, time) = (id(&s, at(C)), id(&s, at(D)), id(&s, at(TIME_C)));
    let mut m = Joined::<20, CN, 3>::new(s, JoinRules::SPEC).with_queues();
    for core in 0..3 {
        m.step(JoinStep::Take { core }).unwrap();
    }
    m.check().unwrap();
    assert_eq!((m.running(1), m.armed(1)), (Some(c), Some(4)));
    let call = |m: &mut Joined<20, CN, 3>, core: usize, call: Call| {
        let out = m.step(JoinStep::Call { core, call }).unwrap();
        m.check().unwrap();
        out
    };
    // Unbound while it runs: its core has yet to hear.
    let unbind = Call::Unbind { sched: at(TIME_C) };
    assert_eq!(call(&mut m, 0, unbind), JoinOutcome::Waiting);
    let bind = Call::BindSched {
        thread: at(D),
        sched: at(TIME_C),
    };
    assert_eq!(call(&mut m, 2, bind), JoinOutcome::Done);
    let moved = Call::ConfigureBudget {
        control,
        sched: at(TIME_C),
        budget: 4,
        period: 20,
        core: 2,
    };
    assert_eq!(call(&mut m, 2, moved), JoinOutcome::Done);
    m.step(JoinStep::Yield { core: 2 }).unwrap();
    m.check().unwrap();
    assert_eq!((m.running(2), m.armed(2)), (Some(d), Some(4)));
    assert_eq!(m.running(1), Some(c));
    // Both run to the count their timers stand at.
    m.step(JoinStep::Advance { to: 4 }).unwrap();
    m.check().unwrap();
    m.step(JoinStep::Expire { core: 1 }).unwrap();
    m.check().unwrap();
    assert_eq!(m.running(1), None);
    assert_eq!(m.caps().left_of(time), Some(0));
    assert_eq!(m.caps().filled_at(time), Some(20));
    // The second has an empty budget under it and a timer whose
    // count has come.
    assert_eq!((m.running(2), m.armed(2)), (Some(d), Some(4)));
    m.step(JoinStep::Expire { core: 2 }).unwrap();
    m.check().unwrap();
    assert_ne!(m.running(2), Some(d));
    assert!(!m.caps().can_run(d) && !m.caps().can_run(c));
    assert_eq!(m.caps().filled_at(time), Some(20));
    // The second budget is owed: the next period goes by for it
    // (review finding C-B-11), and so two are the most in any two.
    assert_eq!(m.caps().owes(time), Some(4));
    m.step(JoinStep::Advance { to: 20 }).unwrap();
    m.check().unwrap();
    m.step(JoinStep::Expire { core: 2 }).unwrap();
    m.check().unwrap();
    assert!(!m.caps().can_run(d));
    assert_eq!(m.caps().filled_at(time), Some(40));
    assert_eq!(m.caps().owes(time), Some(0));
}

/// The only thread of a core, out of time: the core halts and its
/// timer wakes it when the period ends.
#[test]
fn a_core_whose_only_thread_is_out_of_time_halts_until_the_period_ends() {
    let mut m = started(&[(TIME_C, 3, 8, 1)], JoinRules::SPEC);
    let [_, _, c] = ids(m.caps());
    assert_eq!((m.running(1), m.armed(1)), (Some(c), Some(3)));
    to(&mut m, 3);
    step(&mut m, JoinStep::Expire { core: 1 });
    m.check().unwrap();
    assert_eq!(m.running(1), None);
    assert!(m.is_idle(1));
    assert_eq!(m.armed(1), Some(8));
    step(&mut m, JoinStep::Halt { core: 1 });
    m.check().unwrap();
    to(&mut m, 8);
    step(&mut m, JoinStep::Expire { core: 1 });
    m.check().unwrap();
    assert_eq!((m.running(1), m.armed(1)), (Some(c), Some(11)));
}

/// Other words for the budget of a thread that another core runs
/// (review finding C-T-5): the call waits for that core, which stops
/// running the thread by the old words, and takes it again by the
/// new ones. A budget that never ended is ended this way.
#[test]
fn other_words_for_a_budget_reach_the_core_that_runs_the_thread() {
    let mut m = started(&[], JoinRules::SPEC);
    let [a, _, c] = ids(m.caps());
    assert_eq!((m.running(0), m.running(1)), (Some(a), Some(c)));
    assert_eq!(m.armed(1), None);
    to(&mut m, 5);
    assert_eq!(
        call(&mut m, 0, budget(TIME_C, 2, 6, 1)),
        JoinOutcome::Waiting
    );
    m.check().unwrap();
    assert_eq!(m.running(1), Some(c));
    step(&mut m, JoinStep::Serve { core: 1 });
    m.check().unwrap();
    // It runs again at once, a period from now with two counts.
    assert_eq!((m.running(1), m.armed(1)), (Some(c), Some(7)));
    assert_eq!(
        step(&mut m, JoinStep::Resume { core: 0 }),
        JoinOutcome::Done
    );
    m.check().unwrap();
    // The same words again are no change, and nobody is asked.
    assert_eq!(call(&mut m, 0, budget(TIME_C, 2, 6, 1)), JoinOutcome::Done);
    // Its time taken while it runs there.
    assert_eq!(
        call(&mut m, 0, budget(TIME_C, 0, 6, 1)),
        JoinOutcome::Waiting
    );
    step(&mut m, JoinStep::Serve { core: 1 });
    m.check().unwrap();
    assert_eq!(m.running(1), None);
    assert_eq!(m.armed(1), None);
}

/// A period starts when the thread becomes ready: what it waited for
/// its core puts no later one off (review finding C-SC-1). It starts
/// when the last one ended, if that was later, and as the thread
/// runs, if it would be over by then.
#[test]
fn a_period_starts_when_the_thread_becomes_ready() {
    // Until when the other thread keeps the core, and when the first
    // period ends.
    for (kept, end) in [(30, 100), (99, 100), (100, 200), (130, 230)] {
        let mut m = started(&[(TIME_B, 4, 100, 0)], JoinRules::SPEC);
        let [_, b, _] = ids(m.caps());
        let time = obj(m.caps(), root(TIME_B));
        assert_eq!(m.caps().period_of(time), Some((false, 0)));
        to(&mut m, kept);
        call(&mut m, 0, wait(u64::MAX));
        m.check().unwrap();
        assert_eq!(m.running(0), Some(b));
        assert_eq!(m.caps().period_of(time), Some((true, end)), "{kept}");
        // It gives the core up with some of its budget left, is ready
        // from then on, and runs again after the period ended.
        call(&mut m, 0, SIGNAL);
        step(&mut m, JoinStep::Yield { core: 0 });
        m.check().unwrap();
        assert_eq!(m.caps().queued_on(b), Some(0));
        to(&mut m, end + 30);
        call(&mut m, 0, wait(u64::MAX));
        m.check().unwrap();
        assert_eq!(m.running(0), Some(b));
        assert_eq!(m.caps().period_of(time), Some((true, end + 100)));
        // Out of time, it is ready again when the timer looks, which
        // is late: the next one starts there.
        to(&mut m, end + 34);
        step(&mut m, JoinStep::Expire { core: 0 });
        assert_eq!(m.caps().filled_at(time), Some(end + 100));
        step(&mut m, JoinStep::Halt { core: 0 });
        to(&mut m, end + 105);
        step(&mut m, JoinStep::Expire { core: 0 });
        m.check().unwrap();
        assert_eq!(m.running(0), Some(b));
        assert_eq!(m.caps().period_of(time), Some((true, end + 205)));
    }
}

/// Without the timer set for the end of a budget, nothing takes the
/// core from the thread: the rule that a count a core keeps has a
/// timer set for it says so.
#[test]
fn a_core_that_does_not_set_its_timer_for_a_budget_breaks_the_rule() {
    let rules = JoinRules {
        arm_own: false,
        ..JoinRules::SPEC
    };
    let mut m = J::<2>::new(world(&[(TIME_A, 10, 10, 0)]), rules).with_queues();
    step(&mut m, JoinStep::Take { core: 0 });
    assert_eq!(m.check(), Err(JoinBroken::LostDeadline));
}

fn key<T: Hash>(t: &T) -> u64 {
    let mut h = DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

/// Every order of the steps below from a started world with budgets,
/// to a depth. Returns the states seen, the first rule broken, and
/// what was seen: a budget ending by the timer, one ending at a
/// call, a context filled again by the timer, and a call that
/// waited for the core that runs the thread.
fn explore(rules: JoinRules, depth: usize) -> (usize, Option<JoinBroken>, [bool; 4]) {
    let mut steps = Vec::new();
    for to in [1, 2, 4] {
        steps.push(JoinStep::Advance { to });
    }
    for core in 0..2 {
        steps.push(JoinStep::Halt { core });
        steps.push(JoinStep::Expire { core });
        steps.push(JoinStep::Retime { core });
        steps.push(JoinStep::Serve { core });
        steps.push(JoinStep::Resume { core });
        steps.push(JoinStep::Yield { core });
        for call in [
            SIGNAL,
            wait(3),
            budget(TIME_A, 1, 4, 0),
            budget(TIME_C, 1, 3, 1),
            budget(TIME_C, 0, 3, 1),
            Call::Suspend { thread: root(B) },
        ] {
            steps.push(JoinStep::Call { core, call });
        }
    }
    let first = started(&[(TIME_A, 2, 4, 0), (TIME_B, 2, 2, 0)], rules);
    let times = [TIME_A, TIME_B, TIME_C].map(|t| obj(first.caps(), root(t)));
    let mut seen = HashSet::from([key(&first)]);
    let mut level = vec![first];
    let mut saw = [false; 4];
    for _ in 0..depth {
        let mut next = Vec::new();
        for m in &level {
            for step in &steps {
                let mut n = m.clone();
                let Ok(outcome) = n.step(*step) else {
                    continue;
                };
                if let Err(broken) = n.check() {
                    return (seen.len(), Some(broken), saw);
                }
                // After a look the timer is set for what the core
                // keeps and for nothing else.
                if let JoinStep::Expire { core } = *step {
                    assert_eq!(n.armed(core), n.wants(core), "after a look");
                }
                // No period starts before the last one ended.
                for t in times {
                    let (_, had) = m.caps().period_of(t).unwrap_or_default();
                    let Some((true, end)) = n.caps().period_of(t) else {
                        continue;
                    };
                    let (_, period) = n.caps().slice_of(t).unwrap();
                    assert!(end == had || end >= had + period, "{had} {end} {step:?}");
                }
                let out = |m: &J<2>| times.map(|t| m.caps().filled_at(t).is_some());
                let (was, is) = (out(m), out(&n));
                let ended = (0..3).any(|i| !was[i] && is[i]);
                saw[0] |= ended && matches!(step, JoinStep::Expire { .. });
                saw[1] |= ended && matches!(step, JoinStep::Call { .. });
                let filled = (0..3).any(|i| was[i] && !is[i]);
                saw[2] |= filled && matches!(step, JoinStep::Expire { .. });
                let asked = matches!(
                    step,
                    JoinStep::Call {
                        call: Call::ConfigureBudget { .. },
                        ..
                    }
                );
                saw[3] |= asked && outcome == JoinOutcome::Waiting;
                if seen.insert(key(&n)) {
                    next.push(n);
                }
            }
        }
        level = next;
    }
    (seen.len(), None, saw)
}

#[test]
fn no_order_of_calls_budgets_and_time_breaks_a_rule() {
    let (states, broken, saw) = explore(JoinRules::SPEC, 5);
    assert_eq!(broken, None);
    println!("{states} states");
    assert!(states > 2000, "{states}");
    assert_eq!(saw, [true; 4]);
    // The end of a budget is the acting core's own to set its timer
    // for: no other core's call makes it earlier without a record.
    let rules = JoinRules {
        arm_own: false,
        ..JoinRules::SPEC
    };
    let (_, broken, _) = explore(rules, 5);
    assert_eq!(broken, Some(JoinBroken::LostDeadline));
    // No call of one core makes the end of a budget on another
    // earlier but by a record, which that core answers: with nobody
    // told to set a timer again, nothing is late here. (The waits of
    // `joined_clock` are what that rule is for, and its enumeration
    // finds the rule taken away.)
    let rules = JoinRules {
        tell_timer: false,
        ..JoinRules::SPEC
    };
    let (_, broken, _) = explore(rules, 5);
    assert_eq!(broken, None);
}

/// The counts the kernel spent on an interrupt are not taken from
/// the budget of the thread that happened to run (review finding
/// C-B-4), and the timer is not set again for them: it fires where
/// the budget would have ended, the core finds some of it left and
/// sets the timer for that (C-B-5). Never more is left out than the
/// time since the core last counted.
#[test]
fn counts_spent_on_an_interrupt_are_not_taken_from_the_budget() {
    let mut m = started(&[(TIME_A, 4, 10, 0)], JoinRules::SPEC);
    let [a, _, _] = ids(m.caps());
    let time = obj(m.caps(), root(TIME_A));
    assert_eq!((m.running(0), m.armed(0)), (Some(a), Some(4)));
    to(&mut m, 2);
    step(&mut m, JoinStep::Uncount { core: 0, by: 1 });
    m.check().unwrap();
    assert_eq!((m.uncounted(0), m.armed(0)), (1, Some(4)));
    // A core that counts for no budget leaves nothing out.
    step(&mut m, JoinStep::Uncount { core: 1, by: 1 });
    assert_eq!(m.uncounted(1), 0);
    to(&mut m, 4);
    step(&mut m, JoinStep::Expire { core: 0 });
    m.check().unwrap();
    assert_eq!(m.running(0), Some(a));
    assert_eq!(m.caps().left_of(time), Some(1));
    assert_eq!((m.uncounted(0), m.armed(0)), (0, Some(5)));
    // More than the time since the core last counted is not left out.
    step(&mut m, JoinStep::Uncount { core: 0, by: 7 });
    assert_eq!(m.uncounted(0), 0);
    to(&mut m, 5);
    step(&mut m, JoinStep::Uncount { core: 0, by: 7 });
    assert_eq!(m.uncounted(0), 1);
    step(&mut m, JoinStep::Expire { core: 0 });
    m.check().unwrap();
    assert_eq!(m.caps().left_of(time), Some(1));
}
