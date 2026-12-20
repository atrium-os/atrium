//! The lock and shootdown model (`Machine`, kernel spec §5.5): every
//! interleaving of a few cores is enumerated, not sampled.
//!
//! For each machine size, the whole graph of reachable states is built.
//! Then:
//! - every invariant holds in every state (no core can reach memory the
//!   kernel believes unreachable, no sealed frame is writable anywhere, no
//!   frame is writable and executable at once, counting TLBs);
//! - from every state, a state with nothing in progress can be reached:
//!   there is no deadlock, and no state from which some call can never
//!   finish whatever the others do.
//!
//! The second is not a fairness proof: it says a way out always exists,
//! not that a scheduler takes it. The lock's fairness is the lock's.
//!
//! The same enumeration with one rule switched off must fail, each in the
//! way the rule is there to prevent. That is the positive control.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]

use std::collections::HashMap;

use columen_model::{Access, Broken, Call, Machine, Mode, Outcome, Policy, Refusal, Step, Table};

const ACCESSES: [Access; 3] = [Access::Read, Access::Write, Access::Exec];

fn steps(cores: usize, frames: usize, tables: bool) -> Vec<Step> {
    let mut out = Vec::new();
    for core in 0..cores {
        for frame in 0..frames {
            for access in ACCESSES {
                out.push(Step::Enter {
                    core,
                    call: Call::Map { frame, access },
                });
                out.push(Step::Touch {
                    core,
                    frame,
                    access,
                });
            }
            out.push(Step::Enter {
                core,
                call: Call::Unmap { frame },
            });
            out.push(Step::Enter {
                core,
                call: Call::Seal { frame },
            });
        }
        out.push(Step::Enter {
            core,
            call: Call::UnmapAll,
        });
        if tables {
            for call in [
                Call::DeleteTable,
                Call::UnmapTable,
                Call::MapTable,
                Call::ReuseTable,
            ] {
                out.push(Step::Enter { core, call });
            }
        }
        out.push(Step::Acquire { core });
        out.push(Step::Run { core });
        out.push(Step::Interrupt { core });
        out.push(Step::Poll { core });
        out.push(Step::Resume { core });
    }
    out
}

/// An upper bound on the steps of its own a core in the kernel still has
/// to take before it is back in user mode. Every such step must lower it:
/// then a call costs its core at most seven steps of its own, whatever
/// the other cores do, and never goes round (review finding C12-1).
fn distance<const C: usize>(mode: Option<Mode<C>>) -> u8 {
    match mode.unwrap() {
        Mode::User => 0,
        Mode::Finishing => 1,
        Mode::WaitAcks => 2,
        Mode::Reholding(_) => 3,
        Mode::Respin(_) => 4,
        Mode::WaitFrame { .. } => 5,
        Mode::Holding(_) => 6,
        Mode::Spin(_) => 7,
    }
}

#[derive(Default, Debug)]
struct Report {
    states: usize,
    edges: usize,
    broken: Option<Broken>,
    /// States from which nothing in progress can ever all finish.
    stuck: usize,
    /// States in which no core can take a step that changes anything,
    /// although something is in progress.
    dead: usize,
    /// States in which a waiting core would still be waiting after every
    /// other core had served its requests.
    unbounded_waits: usize,
    /// Steps of one core that made another core wait for more.
    waits_grown: usize,
    /// States in which, after every core has served its requests, some
    /// core in the kernel has no step of its own to take.
    stalled: usize,
    /// Steps of a core in the kernel that did not bring it nearer to user
    /// mode (see `distance`).
    not_nearer: usize,
    busy: usize,
    again: usize,
    waiting: usize,
    sealed: usize,
    refused_conflict: usize,
    max_waiters: usize,
    /// States by where some address space's table is: taken out,
    /// deleted, its memory reused.
    table_out: usize,
    table_deleted: usize,
    table_reused: usize,
    /// States in which a core remembers a table that is not installed.
    remembered: usize,
    not_empty: usize,
}

fn explore<const C: usize, const S: usize, const F: usize>(policy: Policy) -> Report {
    explore_with::<C, S, F>(policy, false)
}

/// `tables` adds the calls that delete, take out, install and reuse the
/// address spaces' translation tables.
fn explore_with<const C: usize, const S: usize, const F: usize>(
    policy: Policy,
    tables: bool,
) -> Report {
    let all = steps(C, F, tables);
    let start = Machine::<C, S, F>::new(policy);
    let mut index: HashMap<Machine<C, S, F>, usize> = HashMap::new();
    let mut states = vec![start.clone()];
    index.insert(start, 0);
    // For each state, the states that lead to it in one step.
    let mut before: Vec<Vec<u32>> = vec![Vec::new()];
    let mut report = Report::default();
    let mut next = 0;
    while next < states.len() {
        let state = states[next].clone();
        if let Err(b) = state.check() {
            report.broken.get_or_insert(b);
        }
        let waiters = (0..C)
            .filter(|c| {
                matches!(
                    state.mode(*c),
                    Some(Mode::WaitAcks | Mode::Finishing | Mode::WaitFrame { .. })
                )
            })
            .count();
        report.max_waiters = report.max_waiters.max(waiters);
        // A waiting core waits for answers and for nothing else: once every
        // core has served its requests (the lock holder first finishing
        // its call), no core waits for anything.
        let mut drained = state.clone();
        for _ in 0..C * C + C {
            let mut any = false;
            for core in 0..C {
                for step in [
                    Step::Run { core },
                    Step::Interrupt { core },
                    Step::Poll { core },
                ] {
                    any |= drained.step(step).is_ok();
                }
            }
            if !any {
                break;
            }
        }
        if (0..C).any(|c| drained.awaited(c) != 0) {
            report.unbounded_waits += 1;
        }
        // And then every core in the kernel can take a step of its own.
        if (0..C).any(|core| {
            drained.mode(core) != Some(Mode::User)
                && [Step::Acquire { core }, Step::Resume { core }]
                    .into_iter()
                    .all(|step| drained.clone().step(step).is_err())
        }) {
            report.stalled += 1;
        }
        let mut moved = false;
        for step in &all {
            let mut s = state.clone();
            match s.step(*step) {
                Err(columen_model::StepError::NotEnabled) => {
                    assert!(s == state, "a step that cannot happen changed the state");
                    continue;
                }
                Err(e) => panic!("{e:?} at {step:?} in {state:?}"),
                Ok(Outcome::Again) => report.again += 1,
                Ok(Outcome::Busy) => report.busy += 1,
                Ok(Outcome::Waiting) => report.waiting += 1,
                Ok(Outcome::Refused(Refusal::Conflict)) => report.refused_conflict += 1,
                Ok(Outcome::Refused(Refusal::NotEmpty)) => report.not_empty += 1,
                Ok(_) => {}
            }
            if s == state {
                continue;
            }
            // Nothing another core does makes a waiting core wait for more.
            let by = match *step {
                Step::Enter { core, .. }
                | Step::Touch { core, .. }
                | Step::Acquire { core }
                | Step::Run { core }
                | Step::Interrupt { core }
                | Step::Poll { core }
                | Step::Resume { core } => core,
            };
            if (0..C).any(|w| w != by && s.awaited(w) > state.awaited(w)) {
                report.waits_grown += 1;
            }
            if matches!(
                step,
                Step::Acquire { .. } | Step::Run { .. } | Step::Resume { .. }
            ) && distance(s.mode(by)) >= distance(state.mode(by))
            {
                report.not_nearer += 1;
            }
            moved = true;
            report.edges += 1;
            let to = *index.entry(s.clone()).or_insert_with(|| {
                states.push(s);
                before.push(Vec::new());
                states.len() - 1
            });
            before[to].push(u32::try_from(next).unwrap());
        }
        if !moved && !state.is_quiescent() {
            report.dead += 1;
        }
        if (0..F).any(|f| state.is_sealed(f)) {
            report.sealed += 1;
        }
        let any_table = |t| (0..S).any(|s| state.table_of(s) == Some(t));
        report.table_out += usize::from(any_table(Table::Out));
        report.table_deleted += usize::from(any_table(Table::Deleted));
        report.table_reused += usize::from(any_table(Table::Reused));
        if (0..C).any(|c| state.walks(c) && state.table_of(c % S) != Some(Table::Installed)) {
            report.remembered += 1;
        }
        next += 1;
    }
    // Backwards from the states with nothing in progress.
    let mut reaches = vec![false; states.len()];
    let mut work: Vec<usize> = Vec::new();
    for (i, s) in states.iter().enumerate() {
        if s.is_quiescent() {
            reaches[i] = true;
            work.push(i);
        }
    }
    while let Some(i) = work.pop() {
        for p in &before[i] {
            let p = *p as usize;
            if !reaches[p] {
                reaches[p] = true;
                work.push(p);
            }
        }
    }
    report.states = states.len();
    report.stuck = reaches.iter().filter(|r| !**r).count();
    eprintln!("cores {C}, spaces {S}, frames {F}, tables {tables}, {policy:?}: {report:?}");
    report
}

fn sound<const C: usize>(r: &Report) {
    assert_eq!(r.broken, None);
    assert_eq!(r.stuck, 0);
    assert_eq!(r.dead, 0);
    assert_eq!(r.unbounded_waits, 0);
    assert_eq!(r.waits_grown, 0);
    assert_eq!((r.stalled, r.not_nearer), (0, 0));
    // The interesting cases were reached.
    assert!(r.waiting > 0 && r.again > 0 && r.sealed > 0 && r.refused_conflict > 0);
    assert!(r.max_waiters >= 2, "never two cores waiting at once");
    if C >= 3 {
        assert!(r.busy > 0, "no call was ever sent back as busy");
    }
}

#[test]
fn two_cores_two_frames_every_interleaving() {
    sound::<2>(&explore::<2, 1, 2>(Policy::SPEC));
}

#[test]
fn two_address_spaces_every_interleaving() {
    sound::<2>(&explore::<2, 2, 1>(Policy::SPEC));
}

#[test]
fn three_cores_every_interleaving() {
    let r = explore::<3, 1, 1>(Policy::SPEC);
    sound::<3>(&r);
    assert!(r.max_waiters == 3);
}

#[test]
fn three_cores_two_address_spaces_every_interleaving() {
    sound::<3>(&explore::<3, 2, 1>(Policy::SPEC));
}

/// One core per address space: the owner and two holders of the same
/// frame elsewhere (the case of review finding C11-2, in which readers
/// kept a waiting `seal` waiting for ever).
#[test]
fn three_cores_three_address_spaces_every_interleaving() {
    sound::<3>(&explore::<3, 3, 1>(Policy::SPEC));
}

/// Review finding H4: a core that keeps the lock while it waits for the
/// others deadlocks with a core that waits for the lock and does not serve
/// requests.
#[test]
fn waiting_with_the_lock_deadlocks_unless_spinners_poll() {
    let r = explore::<2, 1, 1>(Policy {
        holder_waits: true,
        poll_while_spinning: false,
        ..Policy::SPEC
    });
    assert_eq!(r.broken, None);
    assert!(r.stuck > 0 && r.dead > 0, "{r:?}");
}

/// Two cores that each wait for the other to answer, neither serving
/// requests while it waits, never finish.
#[test]
fn waiting_without_polling_deadlocks() {
    let r = explore::<2, 1, 2>(Policy {
        poll_while_waiting: false,
        ..Policy::SPEC
    });
    assert_eq!(r.broken, None);
    assert!(r.stuck > 0 && r.dead > 0, "{r:?}");
}

/// Without shootdown a core keeps a translation the kernel has forgotten.
#[test]
fn without_shootdown_a_stale_translation_survives() {
    let r = explore::<2, 1, 1>(Policy {
        shoot_down: false,
        ..Policy::SPEC
    });
    assert!(r.broken.is_some(), "{r:?}");
}

/// The case behind C1-9, step by step: core 1 can still write through its
/// TLB after core 0 unmapped the frame, and `seal` waits until it cannot.
#[test]
fn seal_waits_for_the_last_core_to_forget() {
    let mut m = Machine::<3, 1, 1>::new(Policy::SPEC);
    let call = |m: &mut Machine<3, 1, 1>, core, call| {
        m.step(Step::Enter { core, call }).unwrap();
        m.step(Step::Acquire { core }).unwrap();
        m.step(Step::Run { core }).unwrap()
    };
    let write = Access::Write;
    let map = Call::Map {
        frame: 0,
        access: write,
    };
    assert_eq!(call(&mut m, 0, map), Outcome::Done);
    let touch = |m: &mut Machine<3, 1, 1>, core| {
        m.step(Step::Touch {
            core,
            frame: 0,
            access: write,
        })
        .unwrap()
    };
    assert_eq!(touch(&mut m, 1), Outcome::Allowed);
    // Core 0 unmaps: out of the table, but core 1 still holds it.
    assert_eq!(call(&mut m, 0, Call::Unmap { frame: 0 }), Outcome::Waiting);
    assert_eq!(m.mapped(0, 0), None);
    assert_eq!(touch(&mut m, 1), Outcome::Allowed);
    assert_eq!(touch(&mut m, 2), Outcome::Fault);
    assert!(!m.reusable(0));
    // Core 2 tries to seal: it must wait, and it gave the lock back.
    assert_eq!(call(&mut m, 2, Call::Seal { frame: 0 }), Outcome::Again);
    assert!(!m.is_sealed(0));
    assert!(matches!(
        m.mode(2),
        Some(Mode::WaitFrame {
            call: Call::Seal { frame: 0 },
            ..
        })
    ));
    assert_eq!((m.awaited(0), m.awaited(2)), (2, 2));
    // Neither waiting core can go on before core 1 has answered, although
    // core 2 has (it polls while it waits).
    m.step(Step::Poll { core: 2 }).unwrap();
    assert!(m.step(Step::Resume { core: 0 }).is_err());
    assert!(m.step(Step::Resume { core: 2 }).is_err());
    m.step(Step::Interrupt { core: 1 }).unwrap();
    assert_eq!(touch(&mut m, 1), Outcome::Fault);
    assert!(m.reusable(0));
    assert_eq!(m.step(Step::Resume { core: 0 }), Ok(Outcome::Stepped));
    assert_eq!(m.step(Step::Resume { core: 0 }), Ok(Outcome::Done));
    m.step(Step::Resume { core: 2 }).unwrap();
    assert_eq!(m.mode(2), Some(Mode::Respin(Call::Seal { frame: 0 })));
    m.step(Step::Acquire { core: 2 }).unwrap();
    assert_eq!(m.step(Step::Run { core: 2 }), Ok(Outcome::Done));
    assert!(m.is_sealed(0));
    assert!(m.is_quiescent());
    m.check().unwrap();
    // And nothing maps it writable again.
    assert_eq!(call(&mut m, 1, map), Outcome::Refused(Refusal::Sealed));
}

/// Which rules are needed for what. With the holder never waiting, a core
/// that spins for the lock without serving requests cannot deadlock
/// anyone: the lock always comes free. But the wait is then no longer
/// bounded by the other cores answering: an `unmap` waits for every
/// spinner to get the lock, finish its call and return to user mode. And
/// a holder that does wait is safe only as long as every spinner polls.
/// The spec requires both rules, so that neither depends on the other.
#[test]
fn what_each_rule_is_needed_for() {
    let no_spin_poll = explore::<3, 1, 1>(Policy {
        poll_while_spinning: false,
        ..Policy::SPEC
    });
    assert_eq!(no_spin_poll.broken, None);
    assert_eq!((no_spin_poll.stuck, no_spin_poll.dead), (0, 0));
    assert!(no_spin_poll.unbounded_waits > 0);
    let holder_waits = explore::<3, 1, 1>(Policy {
        holder_waits: true,
        ..Policy::SPEC
    });
    assert_eq!(holder_waits.broken, None);
    assert_eq!((holder_waits.stuck, holder_waits.dead), (0, 0));
}

/// Review finding C11-1: between seeing that every core has answered and
/// retiring the record, another core maps the page again, a third loads
/// it, and the mapping is unmapped again. The first core's late retiring
/// must not take the second invalidation with it.
#[test]
fn a_late_retiring_does_not_erase_a_later_invalidation() {
    type M = Machine<3, 1, 1>;
    let mut m = M::new(Policy::SPEC);
    let call = |m: &mut M, core, call| {
        m.step(Step::Enter { core, call }).unwrap();
        m.step(Step::Acquire { core }).unwrap();
        m.step(Step::Run { core }).unwrap()
    };
    let map = Call::Map {
        frame: 0,
        access: Access::Write,
    };
    let unmap = Call::Unmap { frame: 0 };
    assert_eq!(call(&mut m, 0, map), Outcome::Done);
    assert_eq!(call(&mut m, 0, unmap), Outcome::Waiting);
    m.step(Step::Interrupt { core: 1 }).unwrap();
    m.step(Step::Interrupt { core: 2 }).unwrap();
    // Core 0 has seen that everyone answered, and stops there.
    assert_eq!(m.step(Step::Resume { core: 0 }), Ok(Outcome::Stepped));
    assert_eq!(m.mode(0), Some(Mode::Finishing));
    assert_eq!(call(&mut m, 1, map), Outcome::Done);
    let touch = Step::Touch {
        core: 2,
        frame: 0,
        access: Access::Write,
    };
    assert_eq!(m.step(touch), Ok(Outcome::Allowed));
    assert_eq!(call(&mut m, 1, unmap), Outcome::Waiting);
    // Now core 0 retires its record.
    assert_eq!(m.step(Step::Resume { core: 0 }), Ok(Outcome::Done));
    m.check().unwrap();
    // Core 2 can still write, and the kernel knows: the frame is not
    // reusable and core 1's unmap has not returned.
    assert_eq!(m.cached(2, 0), Some(Access::Write));
    assert!(!m.reusable(0));
    assert!(m.step(Step::Resume { core: 1 }).is_err());
    m.step(Step::Interrupt { core: 0 }).unwrap();
    m.step(Step::Interrupt { core: 2 }).unwrap();
    assert_eq!(m.step(touch), Ok(Outcome::Fault));
    assert!(m.reusable(0));
}

/// Review finding C12-2: removing many mappings costs one round of
/// requests. Core 0 maps two frames, core 1 loads both, core 0 removes
/// both at once: one request to core 1 covers both, and neither frame is
/// reusable until it has answered.
#[test]
fn one_invalidation_covers_a_batch_of_mappings() {
    type M = Machine<2, 1, 2>;
    let mut m = M::new(Policy::SPEC);
    let call = |m: &mut M, core, call| {
        m.step(Step::Enter { core, call }).unwrap();
        m.step(Step::Acquire { core }).unwrap();
        m.step(Step::Run { core }).unwrap()
    };
    for (frame, access) in [(0, Access::Write), (1, Access::Read)] {
        assert_eq!(call(&mut m, 0, Call::Map { frame, access }), Outcome::Done);
        let touch = Step::Touch {
            core: 1,
            frame,
            access,
        };
        assert_eq!(m.step(touch), Ok(Outcome::Allowed));
    }
    assert_eq!(call(&mut m, 0, Call::UnmapAll), Outcome::Waiting);
    assert_eq!((m.mapped(0, 0), m.mapped(0, 1)), (None, None));
    assert_eq!(m.awaited(0), 1);
    assert_eq!(m.cached(1, 0), Some(Access::Write));
    assert!(!m.reusable(0) && !m.reusable(1));
    m.check().unwrap();
    // One interrupt, both translations gone.
    m.step(Step::Interrupt { core: 1 }).unwrap();
    assert_eq!((m.cached(1, 0), m.cached(1, 1)), (None, None));
    assert!(m.step(Step::Interrupt { core: 1 }).is_err());
    assert!(m.reusable(0) && m.reusable(1));
    m.step(Step::Resume { core: 0 }).unwrap();
    assert_eq!(m.step(Step::Resume { core: 0 }), Ok(Outcome::Done));
    assert!(m.is_quiescent());
    // Nothing mapped: refused, nothing sent.
    assert_eq!(
        call(&mut m, 0, Call::UnmapAll),
        Outcome::Refused(Refusal::NotMapped)
    );
    assert!(m.is_quiescent());
}

/// With the calls on translation tables: everything `sound` asks, and
/// the table was deleted, taken out, reinstalled and its memory reused,
/// with a core still remembering it along the way.
fn sound_with_tables<const C: usize>(r: &Report) {
    sound::<C>(r);
    assert!(r.table_out > 0 && r.table_deleted > 0 && r.table_reused > 0);
    assert!(r.remembered > 0 && r.not_empty > 0);
}

/// Review findings C19-1 and C20-1, enumerated: no core ever remembers a
/// table the kernel has not asked it to forget, or memory that has
/// stopped being a table; and no sealed frame is written through a
/// translation that a deleted table left behind.
#[test]
fn tables_two_cores_every_interleaving() {
    sound_with_tables::<2>(&explore_with::<2, 1, 1>(Policy::SPEC, true));
}

#[test]
fn tables_two_address_spaces_every_interleaving() {
    // One core in each address space: whoever takes a table out is the
    // only core that could remember it, so nobody ever does.
    let r = explore_with::<2, 2, 1>(Policy::SPEC, true);
    sound::<2>(&r);
    assert!(r.table_out > 0 && r.table_deleted > 0 && r.table_reused > 0);
    assert_eq!(r.remembered, 0);
}

#[test]
fn tables_three_cores_every_interleaving() {
    sound_with_tables::<3>(&explore_with::<3, 1, 1>(Policy::SPEC, true));
}

/// Each of the three table rules is needed: without it the enumeration
/// finds the failure the rule is there to prevent.
#[test]
fn what_each_table_rule_is_needed_for() {
    // Taking a table out without telling the other cores.
    let quiet = explore_with::<2, 1, 1>(
        Policy {
            table_shoot_down: false,
            ..Policy::SPEC
        },
        true,
    );
    assert!(
        matches!(
            quiet.broken,
            Some(Broken::TablePointer | Broken::StaleEntry)
        ),
        "{quiet:?}"
    );
    // Reusing a deleted table's memory before every core has answered.
    let early = explore_with::<2, 1, 1>(
        Policy {
            reuse_waits: false,
            ..Policy::SPEC
        },
        true,
    );
    assert_eq!(early.broken, Some(Broken::TablePointer), "{early:?}");
    // Letting go of a mapping beneath a deleted table before every core
    // has answered.
    let narrow = explore_with::<2, 1, 1>(
        Policy {
            stale_unmap_waits: false,
            ..Policy::SPEC
        },
        true,
    );
    assert!(
        matches!(
            narrow.broken,
            Some(Broken::SealedWritable | Broken::WritableAndExecutable)
        ),
        "{narrow:?}"
    );
}

/// Review finding C20-1, step by step. Core 1 holds a writable
/// translation under the table. Core 0 deletes the table. Core 2 unmaps
/// the frame. The unmap is done at once and waits for its own
/// invalidation like the unmap of a live mapping, and until core 1 has
/// answered the frame cannot be sealed. It is never told to come back
/// later (review findings C25-1 and C26-1).
#[test]
fn unmap_waits_for_a_deleted_table_to_be_forgotten() {
    type M = Machine<3, 1, 1>;
    let mut m = M::new(Policy::SPEC);
    let call = |m: &mut M, core, call| {
        m.step(Step::Enter { core, call }).unwrap();
        m.step(Step::Acquire { core }).unwrap();
        m.step(Step::Run { core }).unwrap()
    };
    let write = Access::Write;
    let map = Call::Map {
        frame: 0,
        access: write,
    };
    let touch = Step::Touch {
        core: 1,
        frame: 0,
        access: write,
    };
    assert_eq!(call(&mut m, 0, map), Outcome::Done);
    assert_eq!(m.step(touch), Ok(Outcome::Allowed));
    assert!(m.walks(1));
    assert_eq!(call(&mut m, 0, Call::DeleteTable), Outcome::Waiting);
    assert_eq!(m.table_of(0), Some(Table::Deleted));
    // The record of the mapping is still there and still counts.
    assert_eq!(m.mapped(0, 0), Some(write));
    // The unmap is not put off: the record goes now, and the call
    // leaves an invalidation of its own and waits for that.
    assert_eq!(call(&mut m, 2, Call::Unmap { frame: 0 }), Outcome::Waiting);
    assert_eq!(m.mapped(0, 0), None);
    // Core 1 still writes, and the kernel knows.
    assert_eq!(m.step(touch), Ok(Outcome::Allowed));
    assert!(!m.reusable(0));
    m.check().unwrap();
    // The waiting cores answer each other, and core 2 still waits for
    // core 1.
    m.step(Step::Poll { core: 2 }).unwrap();
    m.step(Step::Poll { core: 0 }).unwrap();
    assert!(m.step(Step::Resume { core: 2 }).is_err());
    m.check().unwrap();
    m.step(Step::Interrupt { core: 1 }).unwrap();
    assert!(!m.walks(1));
    assert_eq!(m.step(touch), Ok(Outcome::Fault));
    m.step(Step::Resume { core: 2 }).unwrap();
    assert_eq!(m.step(Step::Resume { core: 2 }), Ok(Outcome::Done));
    assert_eq!(call(&mut m, 2, Call::Seal { frame: 0 }), Outcome::Done);
    assert!(m.is_sealed(0));
    m.step(Step::Resume { core: 0 }).unwrap();
    assert_eq!(m.step(Step::Resume { core: 0 }), Ok(Outcome::Done));
    assert_eq!(call(&mut m, 0, Call::ReuseTable), Outcome::Done);
    assert_eq!(m.table_of(0), Some(Table::Reused));
    // No table: nothing can be mapped until a new one is installed.
    let read = Call::Map {
        frame: 0,
        access: Access::Read,
    };
    assert_eq!(call(&mut m, 1, read), Outcome::Refused(Refusal::NoTable));
    assert_eq!(call(&mut m, 1, Call::MapTable), Outcome::Done);
    assert_eq!(call(&mut m, 1, read), Outcome::Done);
    assert_eq!(
        call(&mut m, 1, Call::UnmapTable),
        Outcome::Refused(Refusal::NotEmpty)
    );
    assert!(m.is_quiescent());
    m.check().unwrap();
}

/// Review finding C21-1: a cell that deletes its tables holds up nobody
/// else. Cores 0 and 2 share address space 0, and core 1 has its own.
/// While the invalidation of the shared space's table is unanswered,
/// the calls that depend on a frame's counts go through for core 1 at
/// the first try.
#[test]
fn another_address_space_never_waits_for_a_table() {
    type M = Machine<3, 2, 2>;
    let mut m = M::new(Policy::SPEC);
    let call = |m: &mut M, core, call| {
        m.step(Step::Enter { core, call }).unwrap();
        m.step(Step::Acquire { core }).unwrap();
        m.step(Step::Run { core }).unwrap()
    };
    let map = |frame, access| Call::Map { frame, access };
    assert_eq!(call(&mut m, 0, map(0, Access::Read)), Outcome::Done);
    assert_eq!(call(&mut m, 0, Call::DeleteTable), Outcome::Waiting);
    // Nobody has answered, and nobody does for the rest of the test.
    assert_eq!(m.awaited(0), 2);
    assert_eq!(call(&mut m, 1, map(0, Access::Write)), Outcome::Done);
    assert_eq!(call(&mut m, 1, map(1, Access::Exec)), Outcome::Done);
    assert_eq!(call(&mut m, 1, Call::Seal { frame: 1 }), Outcome::Done);
    assert_eq!(m.awaited(0), 2);
    m.check().unwrap();
    // The frame beneath the deleted table is another matter: its mapping
    // counts until it is unmapped, and the unmap waits like any other.
    assert_eq!(
        call(&mut m, 1, Call::Seal { frame: 0 }),
        Outcome::Refused(Refusal::Conflict)
    );
    assert_eq!(call(&mut m, 2, Call::Unmap { frame: 0 }), Outcome::Waiting);
}
