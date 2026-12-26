//! Threads run by several cores (kernel spec §5.5 with §3.3; reviews of
//! change sets 29, 39 and 40): a call that leaves a thread unable to run
//! where another core is running it does not return until that core has
//! stopped running it, and the thread's memory stays until then.
#![allow(
    // The model's states are large and these tests hold several by
    // value; the gate gives test threads the stack for it.
    clippy::large_unopt_stack_frames,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};

use columen_model::{
    Access, Error, JoinBroken, JoinError, JoinOutcome, JoinRules, JoinStep, Joined,
    KernelCall as Call, Kind, ObjId, Rights, SlotRef, State,
};

type S = State<14, 16>;
type J<const K: usize> = Joined<14, 16, K>;

const fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
const THREAD: u16 = 2;
const TIME: u16 = 3;
/// The owner's capability to the address space, and the copy handed to
/// whoever put the thread there.
const SPACE: u16 = 4;
const HANDED: u16 = 5;
const FRAME: u16 = 6;
const TABLE: u16 = 7;
const OTHER_SPACE: u16 = 8;
const FREE: u16 = 9;
/// A second thread in the same address space, with time of its own.
const SECOND: u16 = 10;
const SECOND_TIME: u16 = 11;
const BIG: u32 = u32::MAX;

fn control() -> SlotRef {
    S::sched_control_slot()
}

/// One thread, able to run, in an address space with one frame mapped.
fn world() -> S {
    let mut s = S::boot_with_sched(16).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Thread, 0, &[root(THREAD)]).unwrap();
    s.retype(u, Kind::SchedContext, 0, &[root(TIME)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE), root(OTHER_SPACE)])
        .unwrap();
    s.retype(u, Kind::Frame, 0, &[root(FRAME)]).unwrap();
    s.retype(u, Kind::PageTable, 0, &[root(TABLE)]).unwrap();
    s.map_table(root(TABLE), root(SPACE)).unwrap();
    s.map(root(FRAME), root(SPACE), Access::Write, None)
        .unwrap();
    s.copy(root(SPACE), root(HANDED), Rights::READ.union(Rights::WRITE))
        .unwrap();
    s.set_space(root(THREAD), root(HANDED)).unwrap();
    s.bind_sched(root(THREAD), root(TIME)).unwrap();
    s.configure_sched(control(), root(TIME), true).unwrap();
    s.resume(root(THREAD)).unwrap();
    s.retype(u, Kind::Thread, 0, &[root(SECOND)]).unwrap();
    s.retype(u, Kind::SchedContext, 0, &[root(SECOND_TIME)])
        .unwrap();
    s.set_space(root(SECOND), root(HANDED)).unwrap();
    s.bind_sched(root(SECOND), root(SECOND_TIME)).unwrap();
    s.configure_sched(control(), root(SECOND_TIME), true)
        .unwrap();
    s.resume(root(SECOND)).unwrap();
    s.check().unwrap();
    s
}

fn thread(s: &S) -> ObjId {
    s.cap(root(THREAD)).unwrap().unwrap().obj
}

fn call<const K: usize>(m: &mut J<K>, core: usize, call: Call) -> JoinOutcome {
    m.step(JoinStep::Call { core, call }).unwrap()
}

const DISPATCH: JoinStep = JoinStep::Dispatch {
    core: 1,
    thread: root(THREAD),
};
const TOUCH: JoinStep = JoinStep::Touch {
    core: 1,
    slot: root(FRAME),
};

/// Core 1 runs the thread and has used the frame.
fn run<const K: usize>(rules: JoinRules) -> J<K> {
    let mut m = J::<K>::new(world(), rules);
    assert_eq!(m.step(DISPATCH), Ok(JoinOutcome::Stepped));
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Loaded));
    m.check().unwrap();
    m
}

/// The rule itself, written here and not taken from the model: once no
/// call is waiting, whatever a core runs can run, in the address space
/// its thread holds a capability to.
fn settled<const K: usize>(m: &J<K>) -> bool {
    if (0..K).any(|k| m.is_waiting(k)) {
        return true;
    }
    (0..K).all(|k| {
        m.running(k).is_none_or(|t| {
            m.caps().can_run(t)
                && m.caps().thread_space(t).is_some()
                && m.caps().thread_space(t) == m.root_of(k)
        })
    })
}

fn delete(slot: u16) -> Call {
    Call::Delete {
        slot: root(slot),
        budget: BIG,
    }
}

/// Each call that leaves the thread unable to run where it is running.
fn stops() -> Vec<(&'static str, Call)> {
    vec![
        (
            "suspend",
            Call::Suspend {
                thread: root(THREAD),
            },
        ),
        ("delete the thread", delete(THREAD)),
        ("delete its SchedContext", delete(TIME)),
        (
            "unbind its SchedContext",
            Call::Unbind { sched: root(TIME) },
        ),
        (
            "take its time out",
            Call::Configure {
                control: control(),
                sched: root(TIME),
                time: false,
            },
        ),
        (
            "revoke the address space",
            Call::Revoke {
                slot: root(SPACE),
                budget: BIG,
            },
        ),
        (
            "put it in another address space",
            Call::SetSpace {
                thread: root(THREAD),
                space: root(OTHER_SPACE),
            },
        ),
    ]
}

#[test]
fn a_thread_running_on_another_core_is_stopped_before_the_call_returns() {
    for (name, stop) in stops() {
        let mut m = run::<3>(JoinRules::SPEC);
        let t = thread(m.caps());
        assert_eq!(call(&mut m, 0, stop), JoinOutcome::Waiting, "{name}");
        m.check().unwrap();
        // Until core 1 has been told, it runs on, and its thread's memory
        // is there to save the registers into.
        assert_eq!(m.running(1), Some(t), "{name}");
        assert_eq!(m.caps().object_kind(t), Some(Kind::Thread), "{name}");
        // Nobody else starts it meanwhile.
        let elsewhere = JoinStep::Dispatch {
            core: 2,
            thread: root(THREAD),
        };
        assert_eq!(m.step(elsewhere), Err(JoinError::NotEnabled), "{name}");
        assert_eq!(
            m.step(JoinStep::Resume { core: 0 }),
            Err(JoinError::NotEnabled)
        );
        m.step(JoinStep::Serve { core: 2 }).unwrap();
        assert_eq!(
            m.step(JoinStep::Resume { core: 0 }),
            Err(JoinError::NotEnabled)
        );
        m.step(JoinStep::Serve { core: 1 }).unwrap();
        assert_eq!(m.running(1), None, "{name}");
        m.check().unwrap();
        assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
        m.check().unwrap();
        assert!(settled(&m), "{name}");
        if stop == delete(THREAD) {
            assert_eq!(m.caps().object_kind(t), None);
        }
    }
}

/// Review finding C41-1: a thread that a committed call has stopped makes
/// no call of its own in the time its core takes to answer. Otherwise a
/// suspended thread resumes itself and the suspender is told "done" of a
/// thread that runs.
#[test]
fn a_stopped_thread_makes_no_call_before_its_core_has_answered() {
    let undo = [
        Call::ResumeThread {
            thread: root(THREAD),
        },
        Call::SetSpace {
            thread: root(THREAD),
            space: root(SPACE),
        },
        Call::Copy {
            src: root(FRAME),
            dst: root(FREE),
            mask: Rights::READ,
        },
    ];
    for again in undo {
        let mut m = run::<2>(JoinRules::SPEC);
        let t = thread(m.caps());
        let suspend = Call::Suspend {
            thread: root(THREAD),
        };
        assert_eq!(call(&mut m, 0, suspend), JoinOutcome::Waiting);
        let before = m.caps().clone();
        assert_eq!(call(&mut m, 1, again), JoinOutcome::Fault);
        assert_eq!(m.caps(), &before);
        assert_eq!(m.running(1), None);
        m.check().unwrap();
        m.step(JoinStep::Serve { core: 1 }).unwrap();
        assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
        assert!(!m.caps().can_run(t));
        m.check().unwrap();
    }
}

/// A core keeps the floating-point registers of the last thread it ran.
/// The thread is not started elsewhere until they are saved, and is not
/// destroyed under them.
#[test]
fn a_thread_is_not_freed_or_moved_while_a_core_holds_its_registers() {
    let mut m = run::<3>(JoinRules::SPEC);
    let t = thread(m.caps());
    assert_eq!(
        m.step(JoinStep::Yield { core: 1 }),
        Ok(JoinOutcome::Stepped)
    );
    let elsewhere = JoinStep::Dispatch {
        core: 2,
        thread: root(THREAD),
    };
    assert_eq!(m.step(elsewhere), Err(JoinError::NotEnabled));
    let mut moved = m.clone();
    assert_eq!(
        moved.step(JoinStep::SaveFpu { core: 1 }),
        Ok(JoinOutcome::Stepped)
    );
    assert_eq!(moved.step(elsewhere), Ok(JoinOutcome::Stepped));
    moved.check().unwrap();
    // Nobody runs it, and its memory still waits for core 1.
    assert_eq!(call(&mut m, 0, delete(THREAD)), JoinOutcome::Waiting);
    assert_eq!(m.caps().object_kind(t), Some(Kind::Thread));
    m.check().unwrap();
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.caps().object_kind(t), None);
    m.check().unwrap();
    // With the registers saved first, deleting it waits for nobody.
    assert_eq!(
        moved.step(JoinStep::Yield { core: 2 }),
        Ok(JoinOutcome::Stepped)
    );
    assert_eq!(
        moved.step(JoinStep::SaveFpu { core: 2 }),
        Ok(JoinOutcome::Stepped)
    );
    assert_eq!(call(&mut moved, 0, delete(THREAD)), JoinOutcome::Done);
    moved.check().unwrap();
}

/// The registers of a stopped thread that a core still has loaded
/// (kernel spec §4.3b): a call on another core that comes for them
/// is `Busy` and has that core asked; when the core serves they are
/// saved and the call is made. It is never `Busy` for good. The
/// calling core's own are saved by the call. Words the machine
/// refuses are refused before any of it.
#[test]
fn registers_on_another_core_come_home_when_it_serves() {
    let mut m = run::<3>(JoinRules::SPEC);
    let t = thread(m.caps());
    let read = Call::ReadRegisters {
        thread: root(THREAD),
    };
    let write = |ok| Call::WriteRegisters {
        thread: root(THREAD),
        ok,
    };
    let stop = Call::Suspend {
        thread: root(THREAD),
    };
    assert_eq!(call(&mut m, 0, read), JoinOutcome::Refused(Error::NotReady));
    assert_eq!(
        m.step(JoinStep::Yield { core: 1 }),
        Ok(JoinOutcome::Stepped)
    );
    assert_eq!(call(&mut m, 0, stop), JoinOutcome::Done);
    assert_eq!(m.registers(1), Some(t));
    assert_eq!(
        call(&mut m, 2, write(false)),
        JoinOutcome::Refused(Error::BadArgument)
    );
    assert!(!m.is_asked(1));
    assert_eq!(call(&mut m, 0, read), JoinOutcome::Busy);
    assert_eq!(call(&mut m, 2, write(true)), JoinOutcome::Busy);
    assert!(m.is_asked(1) && !m.is_asked(0) && !m.is_asked(2));
    m.check().unwrap();
    // The calling core's own: saved by the call, nobody asked.
    let mut own = m.clone();
    assert_eq!(call(&mut own, 1, read), JoinOutcome::Done);
    assert_eq!(own.registers(1), None);
    assert_eq!(
        m.step(JoinStep::Serve { core: 1 }),
        Ok(JoinOutcome::Stepped)
    );
    assert!(!m.is_asked(1));
    assert_eq!(m.registers(1), None);
    assert_eq!(
        m.step(JoinStep::Serve { core: 1 }),
        Err(JoinError::NotEnabled)
    );
    assert_eq!(call(&mut m, 0, read), JoinOutcome::Done);
    assert_eq!(call(&mut m, 2, write(true)), JoinOutcome::Done);
    assert_eq!(
        call(
            &mut m,
            2,
            Call::ReadFaults {
                thread: root(THREAD)
            }
        ),
        JoinOutcome::Done
    );
    m.check().unwrap();
}

#[test]
fn a_call_that_stops_the_callers_own_thread_does_not_wait() {
    for (name, stop) in stops() {
        // Revoking the space also removes a mapping: that waits, as ever.
        if matches!(stop, Call::Revoke { .. }) {
            continue;
        }
        let mut m = J::<2>::new(world(), JoinRules::SPEC);
        let own = JoinStep::Dispatch {
            core: 0,
            thread: root(THREAD),
        };
        m.step(own).unwrap();
        assert_eq!(call(&mut m, 0, stop), JoinOutcome::Done, "{name}");
        assert_eq!(m.running(0), None, "{name}");
        assert!(settled(&m), "{name}");
        m.check().unwrap();
    }
}

/// The thread's capability is the last one to its address space: deleting
/// the thread destroys both, and both stay until core 1 has stopped.
#[test]
fn a_thread_and_the_space_only_it_holds_go_together_and_wait_together() {
    let mut m = run::<2>(JoinRules::SPEC);
    let t = thread(m.caps());
    let space = m.caps().cap(root(SPACE)).unwrap().unwrap().obj;
    assert_eq!(call(&mut m, 0, delete(SECOND)), JoinOutcome::Done);
    assert_eq!(call(&mut m, 0, delete(HANDED)), JoinOutcome::Done);
    assert_eq!(call(&mut m, 0, delete(SPACE)), JoinOutcome::Done);
    assert_eq!(m.caps().thread_space(t), Some(space));
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Loaded));
    m.check().unwrap();
    assert_eq!(call(&mut m, 0, delete(THREAD)), JoinOutcome::Waiting);
    m.check().unwrap();
    assert_eq!(m.caps().object_kind(t), Some(Kind::Thread));
    assert_eq!(m.caps().object_kind(space), Some(Kind::AddressSpace));
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.running(1), None);
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.caps().object_kind(t), None);
    assert_eq!(m.caps().object_kind(space), None);
    m.check().unwrap();
}

#[test]
fn a_core_that_runs_a_thread_reaches_only_that_threads_address_space() {
    let mut m = run::<2>(JoinRules::SPEC);
    assert_eq!(
        call(&mut m, 0, Call::Unmap { frame: root(FRAME) }),
        JoinOutcome::Waiting
    );
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    m.step(JoinStep::Resume { core: 0 }).unwrap();
    let table = Call::MapTable {
        table: root(FREE),
        space: root(OTHER_SPACE),
    };
    let make = Call::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::PageTable,
        size_bits: 0,
        dst: root(FREE),
    };
    let map = Call::Map {
        frame: root(FRAME),
        space: root(OTHER_SPACE),
        access: Access::Write,
        grant: None,
    };
    for c in [make, table, map] {
        assert_eq!(call(&mut m, 0, c), JoinOutcome::Done);
    }
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Fault));
    assert_eq!(
        m.step(JoinStep::Yield { core: 1 }),
        Ok(JoinOutcome::Stepped)
    );
    assert_eq!(
        m.step(JoinStep::Yield { core: 1 }),
        Err(JoinError::NotEnabled)
    );
    m.check().unwrap();
}

fn steps() -> Vec<JoinStep> {
    let mut calls: Vec<Call> = stops().into_iter().map(|(_, c)| c).collect();
    calls.extend([
        Call::ResumeThread {
            thread: root(THREAD),
        },
        Call::Configure {
            control: control(),
            sched: root(TIME),
            time: true,
        },
        Call::SetSpace {
            thread: root(THREAD),
            space: root(SPACE),
        },
        delete(HANDED),
        delete(SPACE),
        delete(FRAME),
        Call::Unmap { frame: root(FRAME) },
        // The top table of the thread's address space, out and in.
        Call::UnmapTable { table: root(TABLE) },
        Call::MapTable {
            table: root(TABLE),
            space: root(SPACE),
        },
        delete(TABLE),
        Call::Revoke {
            slot: S::BOOT_UNTYPED_SLOT,
            budget: 2,
        },
        Call::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::Thread,
            size_bits: 0,
            dst: root(FREE),
        },
    ]);
    let mut out = Vec::new();
    for core in 0..2 {
        out.extend(
            calls
                .iter()
                .map(|call| JoinStep::Call { core, call: *call }),
        );
        out.extend([
            JoinStep::Dispatch {
                core,
                thread: root(THREAD),
            },
            JoinStep::Dispatch {
                core,
                thread: root(SECOND),
            },
            JoinStep::Yield { core },
            JoinStep::SaveFpu { core },
            JoinStep::Touch {
                core,
                slot: root(FRAME),
            },
            JoinStep::Serve { core },
            JoinStep::Resume { core },
        ]);
    }
    out
}

#[derive(Default, Debug)]
struct Seen {
    states: usize,
    broken: Option<JoinBroken>,
    /// A call waited for a core to stop running a thread.
    waited: usize,
    /// A thread with no capability left whose memory was still there.
    kept: usize,
    /// A core stopped running a thread on being told.
    stopped: usize,
    /// A thread was started again after being stopped.
    restarted: usize,
}

fn explore(rules: JoinRules, depth: usize) -> Seen {
    let hash = |m: &J<2>| {
        let mut h = DefaultHasher::new();
        m.hash(&mut h);
        h.finish()
    };
    let steps = steps();
    let mut seen = Seen::default();
    let mut visited = HashSet::new();
    let fresh = J::<2>::new(world(), rules);
    let mut level = vec![(run::<2>(rules), false), (fresh, false)];
    for round in 0..depth {
        let mut next = Vec::new();
        for (state, was_stopped) in &level {
            for step in &steps {
                let mut m = state.clone();
                let outcome = match m.step(*step) {
                    Ok(o) => o,
                    Err(JoinError::NotEnabled) => {
                        assert!(&m == state, "{step:?} not enabled and changed something");
                        continue;
                    }
                    Err(e) => panic!("{step:?}: {e:?}"),
                };
                if let Err(b) = m.check() {
                    if seen.broken.is_none() && rules == JoinRules::SPEC {
                        eprintln!("{b:?} after {step:?} -> {outcome:?}");
                    }
                    seen.broken.get_or_insert(b);
                    continue;
                }
                if !settled(&m) {
                    if seen.broken.is_none() {
                        eprintln!("not settled after {step:?} -> {outcome:?}");
                    }
                    seen.broken.get_or_insert(JoinBroken::RunsStopped);
                    continue;
                }
                let t = thread(&world());
                let ran = |j: &J<2>| (0..2).filter(|k| j.running(*k).is_some()).count();
                let mut stopped = *was_stopped;
                if matches!(step, JoinStep::Call { .. })
                    && outcome == JoinOutcome::Waiting
                    && ran(state) > 0
                {
                    seen.waited += 1;
                }
                if matches!(step, JoinStep::Serve { .. }) && ran(&m) < ran(state) {
                    seen.stopped += 1;
                    stopped = true;
                }
                if matches!(step, JoinStep::Dispatch { .. }) && stopped {
                    seen.restarted += 1;
                }
                let named = m.caps().cap(root(THREAD)).ok().flatten().is_some();
                if !named && m.caps().object_kind(t) == Some(Kind::Thread) {
                    seen.kept += 1;
                }
                if visited.insert(hash(&m)) {
                    seen.states += 1;
                    if round + 1 < depth {
                        next.push((m, stopped));
                    }
                }
            }
        }
        level = next;
    }
    eprintln!("{rules:?}, depth {depth}: {seen:?}");
    seen
}

#[test]
fn every_short_interleaving_with_a_running_thread_keeps_every_invariant() {
    let depth = if std::env::var("COLUMEN_FUZZ_STEPS").is_ok() {
        6
    } else {
        5
    };
    let seen = explore(JoinRules::SPEC, depth);
    assert_eq!(seen.broken, None);
    assert!(seen.waited > 0 && seen.kept > 0 && seen.stopped > 0 && seen.restarted > 0);
}

#[test]
fn each_thread_rule_off_is_found() {
    let off = [
        (
            JoinRules {
                stop_threads: false,
                ..JoinRules::SPEC
            },
            JoinBroken::RunsStopped,
        ),
        (
            JoinRules {
                hold_threads: false,
                ..JoinRules::SPEC
            },
            JoinBroken::FreedThread,
        ),
    ];
    // (The rule for the root a core has loaded is switched off in a test
    // of its own below: the scripted case here does not reach it.)
    for (rules, broken) in off {
        // By the scripted case.
        let mut found = None;
        for (_, stop) in stops() {
            let mut m = run::<3>(rules);
            let _ = m.step(JoinStep::Call {
                core: 0,
                call: stop,
            });
            found = found.or(m.check().err());
        }
        assert_eq!(found, Some(broken), "{rules:?}");
        // And by the enumeration.
        let seen = explore(rules, 3);
        assert!(seen.broken.is_some(), "{rules:?} {seen:?}");
    }
}

/// Review finding C-K2a-1. A processor walks from the root it has
/// loaded until it loads another; it does not read the address space's
/// top table again at each access. So when the top table of an address
/// space is taken out, a core running a thread there stops running it
/// when it answers, and the next dispatch reads the root from the
/// address space. Otherwise it would go on walking from a table that
/// is then let go, and whose memory can be made into a frame and
/// filled with entries of an attacker's choice.
#[test]
fn a_core_does_not_keep_walking_from_a_top_table_that_was_taken_out() {
    let serve = JoinStep::Serve { core: 1 };
    let resume = JoinStep::Resume { core: 0 };
    let unmap_table = Call::UnmapTable { table: root(TABLE) };
    let empty = |m: &mut J<2>| {
        let unmap = Call::Unmap { frame: root(FRAME) };
        assert_eq!(call(m, 0, unmap), JoinOutcome::Waiting);
        m.step(serve).unwrap();
        assert_eq!(m.step(resume), Ok(JoinOutcome::Done));
    };

    let mut m = run::<2>(JoinRules::SPEC);
    let t = thread(m.caps());
    let table = m.caps().cap(root(TABLE)).unwrap().unwrap().obj;
    // Removing a mapping does not stop the thread.
    empty(&mut m);
    assert_eq!(m.running(1), Some(t));
    assert_eq!(call(&mut m, 0, unmap_table), JoinOutcome::Waiting);
    // Until core 1 answers it walks from the table, which is still
    // there.
    assert_eq!(m.running(1), Some(t));
    m.check().unwrap();
    m.step(serve).unwrap();
    assert_eq!(m.running(1), None);
    m.check().unwrap();
    assert_eq!(m.step(resume), Ok(JoinOutcome::Done));
    // Nothing runs in an address space with no top table.
    assert_eq!(m.step(DISPATCH), Err(JoinError::NotEnabled));
    assert_eq!(call(&mut m, 0, delete(TABLE)), JoinOutcome::Done);
    assert_eq!(m.caps().object_kind(table), None);
    m.check().unwrap();

    // A call of the thread's own, made after the table went and before
    // its core answered, is not made: the core stops running it at
    // kernel entry.
    let mut m = run::<2>(JoinRules::SPEC);
    empty(&mut m);
    assert_eq!(call(&mut m, 0, unmap_table), JoinOutcome::Waiting);
    let copy = Call::Copy {
        src: root(FRAME),
        dst: root(FREE),
        mask: Rights::READ,
    };
    assert_eq!(call(&mut m, 1, copy), JoinOutcome::Fault);
    assert_eq!(m.running(1), None);
    m.check().unwrap();

    // Without the rule the core answers and runs on, and the table goes
    // from under it.
    let lax = JoinRules {
        reload_roots: false,
        ..JoinRules::SPEC
    };
    let mut m = run::<2>(lax);
    empty(&mut m);
    assert_eq!(call(&mut m, 0, unmap_table), JoinOutcome::Waiting);
    m.check().unwrap();
    m.step(serve).unwrap();
    assert_eq!(m.running(1), Some(t));
    assert_eq!(m.step(resume), Ok(JoinOutcome::Done));
    assert_eq!(m.check(), Err(JoinBroken::StaleRoot));
    assert_eq!(call(&mut m, 0, delete(TABLE)), JoinOutcome::Done);
    assert_eq!(m.check(), Err(JoinBroken::FreedTable));
    // And the search finds it without being told where to look.
    assert_eq!(explore(lax, 4).broken, Some(JoinBroken::StaleRoot));
}

/// A trap is a kernel call only from the page the thread's address
/// space registered (kernel spec §5.2): with no page every trap is a
/// fault, a trap from elsewhere is a fault or, if the space asked for
/// it, goes to the entry in the page; and a thread that was stopped
/// made no trap at all.
#[test]
fn a_trap_is_a_call_only_from_the_page_its_space_registered() {
    let mut s = world();
    // Room for the ticket: the second address space is not needed.
    let (stubs, ticket) = (root(FREE), root(OTHER_SPACE));
    s.delete(ticket, BIG).unwrap();
    s.retype(S::BOOT_UNTYPED_SLOT, Kind::Frame, 0, &[stubs])
        .unwrap();
    s.seal(stubs).unwrap();
    s.endorse(stubs, S::exec_grant_slot(), ticket).unwrap();
    s.map(stubs, root(SPACE), Access::Exec, Some(ticket))
        .unwrap();
    let trap = |m: &mut J<2>, core, from_page| m.step(JoinStep::Trap { core, from_page });
    for dispatch in [false, true] {
        let mut m = J::<2>::new(s.clone(), JoinRules::SPEC);
        assert_eq!(m.step(DISPATCH), Ok(JoinOutcome::Stepped));
        for from_page in [false, true] {
            assert_eq!(trap(&mut m, 1, from_page), Ok(JoinOutcome::TrapFault));
            // A core that runs no thread has nothing that traps.
            assert_eq!(trap(&mut m, 0, from_page), Err(JoinError::NotEnabled));
        }
        // Not with the capability the thread was handed, which lacks
        // the owner's right.
        let register = |space| Call::SetTrapPage {
            space: root(space),
            frame: stubs,
            dispatch,
        };
        assert_eq!(
            call(&mut m, 0, register(HANDED)),
            JoinOutcome::Refused(columen_model::Error::NoRights)
        );
        assert_eq!(call(&mut m, 0, register(SPACE)), JoinOutcome::Done);
        m.check().unwrap();
        let elsewhere = if dispatch {
            JoinOutcome::TrapDispatch
        } else {
            JoinOutcome::TrapFault
        };
        let before = m.clone();
        assert_eq!(trap(&mut m, 1, true), Ok(JoinOutcome::TrapCall));
        assert_eq!(trap(&mut m, 1, false), Ok(elsewhere));
        assert!(m == before);
        // Stopped by a call that is waiting for this core: no trap, and
        // the core runs the thread no more.
        let suspend = Call::Suspend {
            thread: root(THREAD),
        };
        assert_eq!(call(&mut m, 0, suspend), JoinOutcome::Waiting);
        assert_eq!(trap(&mut m, 1, true), Ok(JoinOutcome::Fault));
        assert_eq!(m.running(1), None);
        assert_eq!(trap(&mut m, 1, true), Err(JoinError::NotEnabled));
        m.check().unwrap();
    }
}
