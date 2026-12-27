//! Threads: who can make one run, where it runs, and whose a revoke is
//! (kernel spec §3.2, §3.3, §6.2; review findings C3-2 and C29-1).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use std::collections::HashSet;

use columen_model::{Answered, Error, Kind, ObjId, Progress, Rights, SlotRef, State};

const CN: usize = 16;
type S = State<20, CN>;
const BIG: u32 = 1_000_000;

fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
const U: SlotRef = S::BOOT_UNTYPED_SLOT;
/// Two threads, a SchedContext for each, the address space of both.
const A: u16 = 2;
const B: u16 = 3;
const TIME_A: u16 = 4;
const TIME_B: u16 = 5;
const SPACE: u16 = 6;
/// Untyped memory with the owner's right, and three endpoints made from
/// it in the slots that follow: what a revoke through it takes away.
const MEMORY: u16 = 7;
const MADE: [u16; 3] = [8, 9, 10];
/// A free slot.
const FREE: u16 = 11;

fn obj(s: &S, index: u16) -> ObjId {
    s.cap(root(index)).unwrap().unwrap().obj
}

/// Nothing bound, nothing resumed.
fn made() -> S {
    let mut s = S::boot_with_sched(20).unwrap();
    s.retype(U, Kind::Thread, 0, &[root(A), root(B)]).unwrap();
    s.retype(U, Kind::SchedContext, 0, &[root(TIME_A), root(TIME_B)])
        .unwrap();
    s.retype(U, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    s.retype(U, Kind::Untyped, 16, &[root(MEMORY)]).unwrap();
    s.retype(root(MEMORY), Kind::Endpoint, 0, &MADE.map(root))
        .unwrap();
    s.check().unwrap();
    s
}

/// Both threads running in the address space.
fn running() -> S {
    let mut s = made();
    for (thread, time) in [(A, TIME_A), (B, TIME_B)] {
        s.set_space(root(thread), root(SPACE)).unwrap();
        s.bind_sched(root(thread), root(time)).unwrap();
        s.configure_sched(S::sched_control_slot(), root(time), true)
            .unwrap();
        s.resume(root(thread)).unwrap();
        assert!(s.can_run(obj(&s, thread)));
    }
    s.check().unwrap();
    s
}

/// Thread A in the middle of a revoke through `MEMORY`.
fn revoking() -> S {
    let mut s = running();
    let a = obj(&s, A);
    assert_eq!(s.revoke_as(a, root(MEMORY), 1), Ok(Progress::Preempted));
    assert_eq!(s.revoker(root(MEMORY)), Some(a));
    // While it lasts nobody derives from the memory.
    assert_eq!(
        s.copy(root(MEMORY), root(FREE), Rights::ALL),
        Err(Error::RevokeInProgress)
    );
    s.check().unwrap();
    s
}

#[test]
fn processor_time_is_not_made_from_memory() {
    let mut s = made();
    let a = obj(&s, A);
    let before = s.clone();
    assert_eq!(
        s.retype(U, Kind::SchedControl, 0, &[root(FREE)]),
        Err(Error::WrongKind)
    );
    assert_eq!(s, before);
    // Bound and resumed, with a SchedContext straight from memory: no time.
    s.set_space(root(A), root(SPACE)).unwrap();
    s.bind_sched(root(A), root(TIME_A)).unwrap();
    s.resume(root(A)).unwrap();
    assert!(!s.can_run(a));
    assert_eq!(s.revoke_as(a, root(MEMORY), BIG), Err(Error::NotConfigured));
    // Nothing but the SchedControl puts time in it.
    let control = S::sched_control_slot();
    for other in [U, root(TIME_B), S::exec_grant_slot()] {
        assert_eq!(
            s.configure_sched(other, root(TIME_A), true),
            Err(Error::WrongKind)
        );
    }
    s.copy(control, root(FREE), Rights::READ).unwrap();
    assert_eq!(
        s.configure_sched(root(FREE), root(TIME_A), true),
        Err(Error::NoRights)
    );
    assert!(!s.can_run(a));
    s.configure_sched(control, root(TIME_A), true).unwrap();
    assert!(s.can_run(a));
    s.check().unwrap();
}

#[test]
fn every_call_on_a_thread_needs_the_write_right_and_the_right_kinds() {
    let mut s = made();
    s.copy(root(A), root(FREE), Rights::READ).unwrap();
    let weak = root(FREE);
    let before = s.clone();
    assert_eq!(s.set_space(weak, root(SPACE)), Err(Error::NoRights));
    assert_eq!(s.bind_sched(weak, root(TIME_A)), Err(Error::NoRights));
    assert_eq!(s.resume(weak), Err(Error::NoRights));
    assert_eq!(s.suspend(weak), Err(Error::NoRights));
    assert_eq!(s.set_space(root(A), root(TIME_A)), Err(Error::WrongKind));
    assert_eq!(s.set_space(root(SPACE), root(SPACE)), Err(Error::WrongKind));
    assert_eq!(s.bind_sched(root(A), root(SPACE)), Err(Error::WrongKind));
    assert_eq!(s.unbind_sched(root(A)), Err(Error::WrongKind));
    assert_eq!(s.unbind_sched(root(TIME_A)), Err(Error::NotMapped));
    assert_eq!(s, before);
    s.delete(weak, BIG).unwrap();
    // A read-only capability to the address space or the SchedContext is
    // not enough either.
    for target in [SPACE, TIME_A] {
        s.copy(root(target), root(FREE), Rights::READ).unwrap();
        let call = if target == SPACE {
            s.set_space(root(A), root(FREE))
        } else {
            s.bind_sched(root(A), root(FREE))
        };
        assert_eq!(call, Err(Error::NoRights));
        s.delete(root(FREE), BIG).unwrap();
    }
    // One of each for the other.
    s.bind_sched(root(A), root(TIME_A)).unwrap();
    assert_eq!(
        s.bind_sched(root(A), root(TIME_B)),
        Err(Error::AlreadyMapped)
    );
    assert_eq!(
        s.bind_sched(root(B), root(TIME_A)),
        Err(Error::AlreadyMapped)
    );
    s.unbind_sched(root(TIME_A)).unwrap();
    s.bind_sched(root(B), root(TIME_A)).unwrap();
    s.check().unwrap();
}

/// Review finding C3-2: each way a thread stops gives its revoke up, and
/// what the revoke had removed stays removed.
#[test]
fn a_revoke_is_given_up_when_its_thread_can_no_longer_finish_it() {
    type Stop = fn(&mut S);
    let stops: [(&str, Stop); 7] = [
        ("suspended", |s| s.suspend(root(A)).unwrap()),
        ("its time unbound", |s| {
            s.unbind_sched(root(TIME_A)).unwrap()
        }),
        ("its time taken out", |s| {
            s.configure_sched(S::sched_control_slot(), root(TIME_A), false)
                .unwrap();
        }),
        ("destroyed", |s| {
            s.delete(root(A), BIG).unwrap();
        }),
        ("its SchedContext destroyed", |s| {
            s.delete(root(TIME_A), BIG).unwrap();
        }),
        ("a revoke begun elsewhere", |s| {
            let a = obj(s, A);
            s.revoke_as(a, root(TIME_B), BIG).unwrap();
        }),
        // At once, not when the thread is next about to run (review
        // finding C39-3).
        ("its address space revoked", |s| {
            s.revoke(root(SPACE), BIG).unwrap();
        }),
    ];
    for (name, stop) in stops {
        let mut s = revoking();
        let left = MADE.iter().filter(|m| s.cap(root(**m)).unwrap().is_some());
        let left = left.count();
        assert!(left > 0 && left < MADE.len(), "{name}");
        stop(&mut s);
        s.check().unwrap();
        assert_eq!(s.revoker(root(MEMORY)), None, "{name}");
        assert_eq!(
            s.copy(root(MEMORY), root(FREE), Rights::ALL),
            Ok(()),
            "{name}"
        );
        let now = MADE.iter().filter(|m| s.cap(root(**m)).unwrap().is_some());
        assert_eq!(now.count(), left, "{name}");
    }
}

#[test]
fn a_thread_that_is_only_preempted_keeps_its_revoke_and_finishes_it() {
    let mut s = revoking();
    let a = obj(&s, A);
    // Other threads' calls, and calls on other threads, change nothing.
    s.suspend(root(B)).unwrap();
    s.resume(root(B)).unwrap();
    s.unbind_sched(root(TIME_B)).unwrap();
    assert_eq!(s.revoker(root(MEMORY)), Some(a));
    let mut rounds = 0;
    while s.revoke_as(a, root(MEMORY), 1).unwrap() == Progress::Preempted {
        assert_eq!(s.revoker(root(MEMORY)), Some(a));
        s.check().unwrap();
        rounds += 1;
        assert!(rounds < 10);
    }
    assert_eq!(s.revoker(root(MEMORY)), None);
    assert!(MADE.iter().all(|m| s.cap(root(*m)).unwrap().is_none()));
    s.copy(root(MEMORY), root(FREE), Rights::ALL).unwrap();
    s.check().unwrap();
}

#[test]
fn another_thread_takes_over_a_revoke_and_the_first_one_stopping_changes_nothing() {
    let mut s = revoking();
    let b = obj(&s, B);
    assert_eq!(s.revoke_as(b, root(MEMORY), 1), Ok(Progress::Preempted));
    assert_eq!(s.revoker(root(MEMORY)), Some(b));
    s.check().unwrap();
    s.suspend(root(A)).unwrap();
    s.delete(root(A), BIG).unwrap();
    assert_eq!(s.revoker(root(MEMORY)), Some(b));
    s.check().unwrap();
    s.suspend(root(B)).unwrap();
    assert_eq!(s.revoker(root(MEMORY)), None);
    s.check().unwrap();
}

/// Review finding C39-2 (the reviewer's probe p22). The right to run in
/// an address space comes through a capability and goes with it: the
/// owner hands a holder a copy, the holder puts its thread in the space,
/// the owner revokes, and the thread is out.
#[test]
fn a_thread_leaves_its_address_space_when_the_capability_it_came_through_is_revoked() {
    let mut s = made();
    let (a, space) = (obj(&s, A), obj(&s, SPACE));
    // Reading the space, or writing it, alone is not running in it.
    for part in [Rights::READ, Rights::WRITE] {
        s.copy(root(SPACE), root(FREE), part).unwrap();
        assert_eq!(s.set_space(root(A), root(FREE)), Err(Error::NoRights));
        s.delete(root(FREE), BIG).unwrap();
    }
    s.copy(root(SPACE), root(FREE), Rights::READ.union(Rights::WRITE))
        .unwrap();
    s.set_space(root(A), root(FREE)).unwrap();
    s.bind_sched(root(A), root(TIME_A)).unwrap();
    s.configure_sched(S::sched_control_slot(), root(TIME_A), true)
        .unwrap();
    s.resume(root(A)).unwrap();
    assert_eq!(s.thread_space(a), Some(space));
    assert_eq!(s.fault(a), Err(Error::BadArgument));
    s.check().unwrap();
    // The holder deleting its own copy changes nothing for its thread:
    // the thread's capability passes up to the owner's.
    s.delete(root(FREE), BIG).unwrap();
    assert_eq!(s.thread_space(a), Some(space));
    s.check().unwrap();
    // The owner withdraws what it handed out.
    assert_eq!(s.revoke(root(SPACE), BIG), Ok(Progress::Done));
    assert_eq!(s.thread_space(a), None);
    s.check().unwrap();
    // Resumed, with time, and nowhere to run: it makes no call, and
    // stops at its next step.
    assert!(s.can_run(a));
    assert_eq!(s.revoke_as(a, root(MEMORY), BIG), Err(Error::NotConfigured));
    s.fault(a).unwrap();
    assert!(!s.can_run(a));
    assert_eq!(s.fault(obj(&s, SPACE)), Err(Error::WrongKind));
    s.check().unwrap();
}

/// Review finding C29-1: a thread holds its address space. The space
/// lives while a thread runs in it, whoever else lets go of it, and goes
/// when the memory it was made from is taken back.
#[test]
fn a_thread_keeps_its_address_space_until_it_is_revoked_from_above() {
    let mut s = running();
    let (a, space) = (obj(&s, A), obj(&s, SPACE));
    assert_eq!(s.delete(root(SPACE), BIG), Ok(Progress::Done));
    assert_eq!(s.object_kind(space), Some(Kind::AddressSpace));
    assert_eq!(s.thread_space(a), Some(space));
    s.check().unwrap();
    // Each thread that leaves lets go of it; the last one frees it.
    s.delete(root(A), BIG).unwrap();
    assert_eq!(s.object_kind(space), Some(Kind::AddressSpace));
    s.delete(root(B), BIG).unwrap();
    assert_eq!(s.object_kind(space), None);
    s.check().unwrap();

    // A second choice replaces the first, and a refused one does not.
    let mut s = running();
    s.retype(U, Kind::AddressSpace, 0, &[root(FREE)]).unwrap();
    let other = obj(&s, FREE);
    s.set_space(root(A), root(FREE)).unwrap();
    assert_eq!(s.thread_space(a), Some(other));
    s.check().unwrap();
    let before = s.clone();
    assert_eq!(s.set_space(root(A), root(TIME_A)), Err(Error::WrongKind));
    assert_eq!(s, before);
    assert_eq!(s.thread_space(a), Some(other));

    // Refused because the new space is being revoked: the thread stays
    // where it was.
    let mut refused = 0;
    for first in [true, false] {
        let mut s = running();
        s.revoke(root(MEMORY), BIG).unwrap();
        let (new, other) = if first {
            (MADE[0], MADE[1])
        } else {
            (MADE[1], MADE[0])
        };
        for (slot, kind) in [(MADE[0], first), (MADE[1], !first)] {
            let kind = if kind {
                Kind::AddressSpace
            } else {
                Kind::Endpoint
            };
            s.retype(root(MEMORY), kind, 0, &[root(slot)]).unwrap();
        }
        assert_eq!(s.revoke(root(MEMORY), 1), Ok(Progress::Preempted));
        if s.cap(root(new)).unwrap().is_none() {
            assert!(s.cap(root(other)).unwrap().is_some());
            continue;
        }
        let before = s.clone();
        assert_eq!(
            s.set_space(root(A), root(new)),
            Err(Error::RevokeInProgress)
        );
        assert_eq!(s, before);
        assert_eq!(s.thread_space(a), Some(space));
        refused += 1;
    }
    assert_eq!(refused, 1);

    // The memory under everything is taken back: threads, spaces, all.
    let mut s = running();
    assert_eq!(s.revoke(U, BIG), Ok(Progress::Done));
    assert_eq!(s.object_kind(space), None);
    assert_eq!(s.object_kind(a), None);
    s.check().unwrap();
}

/// Review finding C39-4: a call that removes nothing takes no revoke
/// over.
#[test]
fn a_call_that_does_no_work_takes_no_revoke_over() {
    let mut s = revoking();
    let (a, b) = (obj(&s, A), obj(&s, B));
    assert_eq!(s.revoke_as(b, root(MEMORY), 0), Ok(Progress::Preempted));
    assert_eq!(s.revoker(root(MEMORY)), Some(a));
    s.suspend(root(B)).unwrap();
    assert_eq!(s.revoker(root(MEMORY)), Some(a));
    s.check().unwrap();
}

/// A revoke may remove the thread that makes it, or its time.
#[test]
fn a_revoke_that_takes_its_own_thread_away_is_over() {
    // Made before or after the other things the revoke removes, so that
    // it goes in the revoke's first round or in a later one.
    let cases = [Kind::Thread, Kind::SchedContext]
        .into_iter()
        .flat_map(|k| [(k, true), (k, false)]);
    for (doomed, first) in cases {
        let mut s = running();
        s.revoke(root(MEMORY), BIG).unwrap();
        let others = [root(MADE[1]), root(MADE[2])];
        if first {
            s.retype(root(MEMORY), doomed, 0, &[root(MADE[0])]).unwrap();
        }
        s.retype(root(MEMORY), Kind::Endpoint, 0, &others).unwrap();
        if !first {
            s.retype(root(MEMORY), doomed, 0, &[root(MADE[0])]).unwrap();
        }
        let (thread, time) = match doomed {
            Kind::Thread => (MADE[0], TIME_A),
            _ => (B, MADE[0]),
        };
        s.unbind_sched(root(TIME_A)).unwrap();
        s.unbind_sched(root(TIME_B)).unwrap();
        s.set_space(root(thread), root(SPACE)).unwrap();
        s.bind_sched(root(thread), root(time)).unwrap();
        s.configure_sched(S::sched_control_slot(), root(time), true)
            .unwrap();
        s.resume(root(thread)).unwrap();
        let caller = obj(&s, thread);
        let mut over = false;
        for _ in 0..10 {
            match s.revoke_as(caller, root(MEMORY), 1) {
                Ok(Progress::Preempted) => {}
                Ok(Progress::Done) | Err(Error::NotConfigured) => {
                    over = true;
                    break;
                }
                Err(e) => panic!("{e:?}"),
            }
            s.check().unwrap();
            // Either the caller still runs and the revoke is its own, or
            // the revoke is nobody's and holds nobody up.
            if s.can_run(caller) {
                assert_eq!(s.revoker(root(MEMORY)), Some(caller));
            } else {
                assert_eq!(s.revoker(root(MEMORY)), None);
                assert_eq!(s.copy(root(MEMORY), root(FREE), Rights::ALL), Ok(()));
                s.delete(root(FREE), BIG).unwrap();
            }
        }
        assert!(over);
        s.check().unwrap();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    SetSpace(u16),
    Bind(u16, u16),
    Unbind(u16),
    Configure(u16, u16, bool),
    Resume(u16),
    Suspend(u16),
    Fault(u16),
    RevokeAs(u16, u16, u32),
    Revoke(u16, u32),
    Delete(u16),
    CopyWeak(u16),
    Retype(Kind),
}

fn calls() -> Vec<Call> {
    let control = u16::try_from(CN - 4).unwrap();
    let mut out = vec![
        Call::Configure(control, TIME_A, true),
        Call::Configure(control, TIME_A, false),
        Call::Configure(control, TIME_B, true),
        // Not the SchedControl, and a read-only copy of it.
        Call::Configure(MEMORY, TIME_A, true),
        Call::Configure(FREE, TIME_B, true),
        Call::Unbind(TIME_A),
        Call::Unbind(TIME_B),
        Call::Revoke(MEMORY, 1),
        Call::Revoke(MEMORY, BIG),
        Call::Delete(SPACE),
        Call::Revoke(SPACE, BIG),
        Call::Delete(TIME_A),
        Call::Delete(FREE),
        Call::Delete(MEMORY),
        Call::CopyWeak(control),
        Call::CopyWeak(A),
        Call::Retype(Kind::Thread),
        Call::Retype(Kind::SchedContext),
        Call::Retype(Kind::AddressSpace),
    ];
    for t in [A, B] {
        out.extend([
            Call::SetSpace(t),
            Call::Bind(t, TIME_A),
            Call::Bind(t, TIME_B),
            Call::Resume(t),
            Call::Suspend(t),
            Call::Fault(t),
            Call::RevokeAs(t, MEMORY, 1),
            Call::RevokeAs(t, MEMORY, BIG),
            Call::RevokeAs(t, SPACE, BIG),
            Call::RevokeAs(t, TIME_B, BIG),
            Call::Delete(t),
        ]);
    }
    out
}

/// The thread a call names, if its capability is still there.
fn thread(s: &S, index: u16) -> Option<ObjId> {
    let cap = s.cap(root(index)).ok().flatten()?;
    (cap.kind == Kind::Thread).then_some(cap.obj)
}

fn run(s: &mut S, call: Call) -> Result<(), Error> {
    match call {
        Call::SetSpace(t) => s.set_space(root(t), root(SPACE)),
        Call::Bind(t, time) => s.bind_sched(root(t), root(time)),
        Call::Unbind(time) => s.unbind_sched(root(time)),
        Call::Configure(control, time, on) => s.configure_sched(root(control), root(time), on),
        Call::Resume(t) => s.resume(root(t)),
        Call::Suspend(t) => s.suspend(root(t)),
        Call::Fault(t) => s.fault(thread(s, t).ok_or(Error::EmptySlot)?),
        Call::RevokeAs(t, slot, budget) => {
            let caller = thread(s, t).ok_or(Error::EmptySlot)?;
            s.revoke_as(caller, root(slot), budget).map(|_| ())
        }
        Call::Revoke(slot, budget) => s.revoke(root(slot), budget).map(|_| ()),
        Call::Delete(slot) => s.delete(root(slot), BIG).map(|_| ()),
        Call::CopyWeak(slot) => s.copy(root(slot), root(FREE), Rights::READ),
        Call::Retype(kind) => s.retype(U, kind, 0, &[root(FREE)]),
    }
}

/// The threads that can run, by object.
fn runners(s: &S) -> Vec<ObjId> {
    (0..20).map(ObjId).filter(|t| s.can_run(*t)).collect()
}

#[derive(Default, Debug)]
struct Seen {
    states: usize,
    refused: usize,
    given_up: usize,
    taken_over: usize,
    finished: usize,
    started: usize,
}

/// Every sequence of calls up to a depth, from four starts: the
/// invariants, a refused call changes nothing, a thread comes to run only
/// by a call that could make it, and a revoke in progress is always that
/// of a thread that can run or of nobody.
#[test]
fn every_short_sequence_of_calls_on_threads_keeps_every_invariant() {
    let depth = if std::env::var("COLUMEN_FUZZ_STEPS").is_ok() {
        5
    } else {
        4
    };
    let calls = calls();
    let mut seen = Seen::default();
    let mut visited: HashSet<S> = HashSet::new();
    let mut level = vec![made(), running(), revoking()];
    let mut taken = revoking();
    let b = obj(&taken, B);
    taken.revoke_as(b, root(MEMORY), 1).unwrap();
    level.push(taken);
    for round in 0..depth {
        let mut next = Vec::new();
        for state in &level {
            for call in &calls {
                let mut s = state.clone();
                let result = run(&mut s, *call);
                assert_ne!(result, Err(Error::Internal), "{call:?}");
                if result.is_err() {
                    assert_eq!(&s, state, "{call:?} was refused and changed something");
                    seen.refused += 1;
                    continue;
                }
                if let Err(v) = s.check() {
                    panic!("{call:?}: {v:?}");
                }
                // Time comes from the SchedControl and nowhere else: a
                // thread comes to run only by being resumed, bound, or
                // by its SchedContext being filled through the control.
                let (was, now) = (runners(state), runners(&s));
                let gained = now.iter().any(|t| !was.contains(t));
                let control = u16::try_from(CN - 4).unwrap();
                let may = matches!(
                    call,
                    Call::Resume(_) | Call::Bind(..) | Call::Configure(_, _, true)
                );
                assert!(!gained || may, "{call:?} made a thread run");
                if let Call::Configure(with, ..) = call {
                    assert_eq!(*with, control, "{call:?} was accepted");
                }
                // Whose the revoke is.
                let (before, after) = (state.revoker(root(MEMORY)), s.revoker(root(MEMORY)));
                if let Some(t) = after {
                    assert!(
                        s.can_run(t) && s.thread_space(t).is_some(),
                        "{call:?}: a revoke left with a stopped thread"
                    );
                }
                match (before, after) {
                    (Some(_), None) if s.cap(root(MEMORY)).unwrap().is_none() => {}
                    (Some(_), None) => {
                        if matches!(call, Call::Revoke(MEMORY, _) | Call::RevokeAs(_, MEMORY, _)) {
                            seen.finished += 1;
                        } else {
                            seen.given_up += 1;
                            // Given up, it holds nobody up.
                            let mut probe = s.clone();
                            let _ = probe.delete(root(FREE), BIG);
                            assert_eq!(probe.copy(root(MEMORY), root(FREE), Rights::ALL), Ok(()));
                        }
                    }
                    (Some(x), Some(y)) if x != y => seen.taken_over += 1,
                    (None, Some(_)) => seen.started += 1,
                    _ => {}
                }
                if visited.insert(s.clone()) {
                    seen.states += 1;
                    if round + 1 < depth {
                        next.push(s);
                    }
                }
            }
        }
        level = next;
    }
    eprintln!("{seen:?}");
    assert!(seen.refused > 0 && seen.given_up > 0 && seen.taken_over > 0);
    assert!(seen.finished > 0 && seen.started > 0);
}

/// The registers of a thread are its owner's to read and to write,
/// and only of a thread that does not run on them (kernel spec
/// §4.3b). The owner's write wins over an answer the thread has yet
/// to take, and over what it was to be told beside it (rule S-1f,
/// review finding C-IPC-6).
#[test]
fn registers_are_the_owners_and_only_of_a_thread_that_does_not_run() {
    let mut s = running();
    let (a, copy) = (obj(&s, A), root(FREE));
    assert_eq!(s.read_registers(root(A)), Err(Error::NotReady));
    assert_eq!(s.write_registers(root(A)), Err(Error::NotReady));
    s.suspend(root(A)).unwrap();
    assert_eq!(s.read_registers(root(A)), Ok(a));
    // A copy is never the owner's; the owner's with one right does
    // the one thing.
    s.copy(root(A), copy, Rights::ALL).unwrap();
    assert_eq!(s.read_registers(copy), Err(Error::NoRights));
    assert_eq!(s.write_registers(copy), Err(Error::NoRights));
    assert_eq!(s.read_faults(copy), Ok((false, 0)));
    s.delete(copy, BIG).unwrap();
    s.copy_owner(root(A), copy, Rights::REVOKE.union(Rights::READ))
        .unwrap();
    assert_eq!(s.read_registers(copy), Ok(a));
    assert_eq!(s.write_registers(copy), Err(Error::NoRights));
    s.delete(copy, BIG).unwrap();
    s.copy_owner(root(A), copy, Rights::REVOKE.union(Rights::WRITE))
        .unwrap();
    assert_eq!(s.read_registers(copy), Err(Error::NoRights));
    assert_eq!(s.read_faults(copy), Err(Error::NoRights));
    assert_eq!(s.write_registers(copy), Ok(a));
    s.delete(copy, BIG).unwrap();
    // Other things, and nothing.
    assert_eq!(s.read_registers(root(SPACE)), Err(Error::WrongKind));
    assert_eq!(s.write_registers(root(TIME_A)), Err(Error::WrongKind));
    assert_eq!(s.read_faults(root(SPACE)), Err(Error::WrongKind));
    assert_eq!(s.read_registers(copy), Err(Error::EmptySlot));
    assert_eq!(s.read_faults(copy), Err(Error::EmptySlot));
    // What it had yet to be told is not for the program it is made
    // into; a read leaves it.
    s.tell_later(a, Answered::Nobody).unwrap();
    assert_eq!(s.read_registers(root(A)), Ok(a));
    assert_eq!(s.untold_of(a), Answered::Nobody);
    assert_eq!(s.write_registers(root(A)), Ok(a));
    assert_eq!(s.untold_of(a), Answered::Whole);
    s.check().unwrap();
}
