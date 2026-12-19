//! The capability model run by several cores (`Joined`, kernel spec
//! §5.5 with §3.3 and §3.6).
//!
//! Three kinds of test:
//! - each rule step by step, with the rule on (the call is held back) and
//!   off (an invariant breaks): the positive controls;
//! - every sequence of a few steps of two cores from a prepared world,
//!   with every invariant checked in every state;
//! - long random runs of three cores.
//!
//! The enumeration is by depth, not of the whole graph: the capability
//! model's clock makes the graph infinite.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]

use std::collections::HashSet;

use columen_model::KernelCall as Call;
use columen_model::{
    Access, Error, JoinBroken, JoinError, JoinOutcome, JoinRules, JoinStep, Joined, Kind, ObjId,
    Rights, SlotRef, State,
};

type S = State<8, 12>;
type J<const K: usize> = Joined<8, 12, K>;

const fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: ObjId(0),
        index,
    }
}

const OWNER: u16 = 2;
const SHARED: u16 = 3;
const SPACE: u16 = 4;
const OTHER_SPACE: u16 = 5;
const SPARE: u16 = 6;
const TICKET: u16 = 7;

/// A frame with its owner's capability and a read-write copy, two
/// address spaces, and the copy mapped writable in the first.
fn world() -> S {
    let mut s = S::boot_full(16).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Frame, 0, &[root(OWNER)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE), root(OTHER_SPACE)])
        .unwrap();
    s.copy(root(OWNER), root(SHARED), Rights::READ.union(Rights::WRITE))
        .unwrap();
    s.map(root(SHARED), root(SPACE), Access::Write, None)
        .unwrap();
    s.check().unwrap();
    s
}

fn frame(s: &S) -> ObjId {
    s.cap(root(OWNER)).unwrap().unwrap().obj
}

fn call<const K: usize>(m: &mut J<K>, core: usize, call: Call) -> JoinOutcome {
    m.step(JoinStep::Call { core, call }).unwrap()
}

/// Core 1 writes the frame through its TLB.
fn loaded<const K: usize>(rules: JoinRules) -> J<K> {
    let mut m = J::<K>::new(world(), rules);
    let touch = JoinStep::Touch {
        core: 1,
        slot: root(SHARED),
    };
    assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
    let f = frame(m.caps());
    assert!(m.holds(1, f, Access::Write));
    m.check().unwrap();
    m
}

const UNMAP: Call = Call::Unmap {
    frame: root(SHARED),
};
const SEAL: Call = Call::Seal { frame: root(OWNER) };

#[test]
fn unmap_returns_when_every_core_has_forgotten() {
    let mut m = loaded::<3>(JoinRules::SPEC);
    let f = frame(m.caps());
    assert_eq!(call(&mut m, 0, UNMAP), JoinOutcome::Waiting);
    assert!(m.is_waiting(0));
    // Gone from the capability, still in core 1's TLB, and known.
    assert_eq!(m.caps().mapping(root(SHARED)), Ok(None));
    assert!(m.holds(1, f, Access::Write));
    m.check().unwrap();
    // A waiting core makes no calls and cannot go on yet.
    assert_eq!(
        m.step(JoinStep::Call {
            core: 0,
            call: SEAL
        }),
        Err(JoinError::NotEnabled)
    );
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
    assert!(!m.holds(1, f, Access::Write));
    assert_eq!(
        m.step(JoinStep::Resume { core: 0 }),
        Ok(JoinOutcome::Stepped)
    );
    assert!(m.is_quiescent());
    m.check().unwrap();

    // Without the rule the translation outlives the mapping.
    let mut m = loaded::<3>(JoinRules {
        shoot_down: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, UNMAP), JoinOutcome::Done);
    assert_eq!(m.check(), Err(JoinBroken::StaleEntry));
}

#[test]
fn seal_is_held_back_while_a_core_can_still_write() {
    let mut m = loaded::<3>(JoinRules::SPEC);
    assert_eq!(call(&mut m, 0, UNMAP), JoinOutcome::Waiting);
    // The capability model alone would seal now: no writer is recorded.
    assert_eq!(call(&mut m, 2, SEAL), JoinOutcome::Busy);
    assert!(!m.caps().is_sealed(frame(m.caps())));
    // Nor may the frame be run meanwhile.
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    assert_eq!(call(&mut m, 2, SEAL), JoinOutcome::Done);
    m.check().unwrap();

    let mut m = loaded::<3>(JoinRules {
        linger_blocks: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, UNMAP), JoinOutcome::Waiting);
    assert_eq!(call(&mut m, 2, SEAL), JoinOutcome::Done);
    assert_eq!(m.check(), Err(JoinBroken::SealedWritable));
}

/// Deleting a capability that has a mapping: the mapping goes first and
/// is waited for, the call returns "preempted", and made again it
/// deletes. The frame's memory is not free before that.
#[test]
fn deleting_a_mapped_capability_unmaps_waits_and_is_made_again() {
    let mut m = loaded::<2>(JoinRules::SPEC);
    let f = frame(m.caps());
    let delete = |slot| Call::Delete { slot: root(slot) };
    assert_eq!(call(&mut m, 0, delete(SHARED)), JoinOutcome::Waiting);
    // Not deleted yet: only unmapped.
    assert!(m.caps().holds(root(SHARED)));
    assert_eq!(m.caps().mapping(root(SHARED)), Ok(None));
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    m.step(JoinStep::Resume { core: 0 }).unwrap();
    assert_eq!(call(&mut m, 0, delete(SHARED)), JoinOutcome::Done);
    assert!(!m.caps().holds(root(SHARED)));
    assert_eq!(call(&mut m, 0, delete(OWNER)), JoinOutcome::Done);
    assert_eq!(m.caps().object_kind(f), None);
    m.check().unwrap();
}

#[test]
fn a_frame_is_not_destroyed_while_a_core_can_still_reach_it() {
    let delete = |slot| Call::Delete { slot: root(slot) };
    let mut m = loaded::<3>(JoinRules::SPEC);
    let f = frame(m.caps());
    assert_eq!(call(&mut m, 0, UNMAP), JoinOutcome::Waiting);
    // The copy has no mapping any more and can go; the last capability
    // cannot, because that would free the frame.
    assert_eq!(call(&mut m, 2, delete(SHARED)), JoinOutcome::Done);
    assert_eq!(call(&mut m, 2, delete(OWNER)), JoinOutcome::Preempted);
    assert_eq!(m.caps().object_kind(f), Some(Kind::Frame));
    // The same through the untyped memory it was made from.
    let revoke = Call::Revoke {
        slot: S::BOOT_UNTYPED_SLOT,
    };
    assert_eq!(call(&mut m, 2, revoke), JoinOutcome::Preempted);
    m.check().unwrap();
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    assert_eq!(call(&mut m, 2, delete(OWNER)), JoinOutcome::Done);
    assert_eq!(m.caps().object_kind(f), None);
    m.check().unwrap();

    let mut m = loaded::<3>(JoinRules {
        destroy_waits: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, UNMAP), JoinOutcome::Waiting);
    assert_eq!(call(&mut m, 2, delete(SHARED)), JoinOutcome::Done);
    assert_eq!(call(&mut m, 2, delete(OWNER)), JoinOutcome::Done);
    assert_eq!(m.check(), Err(JoinBroken::FreedFrame));
}

/// Destroying an address space is one record for all of it, and what
/// was mapped there goes on counting until that record is answered
/// (the rule of review finding C20-1, for an address space).
#[test]
fn a_mapping_into_a_destroyed_address_space_waits_for_its_record() {
    let destroy = Call::Delete { slot: root(SPACE) };
    let mut m = loaded::<3>(JoinRules::SPEC);
    let f = frame(m.caps());
    assert_eq!(call(&mut m, 0, destroy), JoinOutcome::Waiting);
    assert_eq!(m.caps().object_kind(ObjId(0)), Some(Kind::CNode));
    assert!(!m.caps().holds(root(SPACE)));
    // Core 1 still writes, and the kernel knows.
    assert!(m.holds(1, f, Access::Write));
    m.check().unwrap();
    // The mapping record is still there and still counts.
    assert_eq!(
        call(&mut m, 2, SEAL),
        JoinOutcome::Refused(Error::MappingConflict)
    );
    assert_eq!(call(&mut m, 2, UNMAP), JoinOutcome::Busy);
    let delete = Call::Delete { slot: root(SHARED) };
    assert_eq!(call(&mut m, 2, delete), JoinOutcome::Preempted);
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    assert_eq!(call(&mut m, 2, UNMAP), JoinOutcome::Done);
    assert_eq!(call(&mut m, 2, SEAL), JoinOutcome::Done);
    m.check().unwrap();

    let mut m = loaded::<3>(JoinRules {
        dead_waits: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, destroy), JoinOutcome::Waiting);
    assert_eq!(call(&mut m, 2, UNMAP), JoinOutcome::Done);
    assert_eq!(call(&mut m, 2, SEAL), JoinOutcome::Done);
    assert_eq!(m.check(), Err(JoinBroken::SealedWritable));
}

/// A revoke that removes more mappings than a record holds does it a
/// record's worth at a time.
#[test]
fn a_revoke_removes_mappings_a_batch_at_a_time() {
    let mut s = world();
    for (slot, space) in [(7, SPACE), (8, OTHER_SPACE), (9, OTHER_SPACE)] {
        s.copy(root(OWNER), root(slot), Rights::READ).unwrap();
        s.map(root(slot), root(space), Access::Read, None).unwrap();
    }
    let mut m = J::<2>::new(s, JoinRules::SPEC);
    let revoke = Call::Revoke { slot: root(OWNER) };
    let mut rounds = 0;
    loop {
        match call(&mut m, 0, revoke) {
            JoinOutcome::Waiting => {
                rounds += 1;
                m.check().unwrap();
                m.step(JoinStep::Serve { core: 1 }).unwrap();
                m.step(JoinStep::Resume { core: 0 }).unwrap();
            }
            JoinOutcome::Done => break,
            other => panic!("{other:?}"),
        }
    }
    // Three distinct translations (two copies map the frame alike), two
    // to a record.
    assert_eq!(rounds, 2);
    assert!(!m.caps().holds(root(SHARED)));
    m.check().unwrap();
}

fn slots() -> [SlotRef; 6] {
    [OWNER, SHARED, SPACE, OTHER_SPACE, SPARE, TICKET].map(root)
}

fn steps(cores: usize) -> Vec<JoinStep> {
    let mut calls = Vec::new();
    let frames = [root(OWNER), root(SHARED), root(SPARE)];
    for f in frames {
        for space in [root(SPACE), root(OTHER_SPACE)] {
            for access in [Access::Read, Access::Write] {
                calls.push(Call::Map {
                    frame: f,
                    space,
                    access,
                    grant: None,
                });
            }
            calls.push(Call::Map {
                frame: f,
                space,
                access: Access::Exec,
                grant: Some(root(TICKET)),
            });
        }
        calls.push(Call::Unmap { frame: f });
        calls.push(Call::Seal { frame: f });
    }
    for slot in slots() {
        calls.push(Call::Delete { slot });
    }
    calls.push(Call::Revoke { slot: root(OWNER) });
    calls.push(Call::Revoke {
        slot: S::BOOT_UNTYPED_SLOT,
    });
    calls.push(Call::Copy {
        src: root(OWNER),
        dst: root(SPARE),
        mask: Rights::READ.union(Rights::WRITE),
    });
    calls.push(Call::Move {
        src: root(SHARED),
        dst: root(SPARE),
    });
    calls.push(Call::Endorse {
        frame: root(OWNER),
        grant: S::exec_grant_slot(),
        dst: root(TICKET),
    });
    // Memory comes back as new objects.
    for kind in [Kind::Frame, Kind::AddressSpace] {
        calls.push(Call::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            size_bits: 0,
            dst: root(SPARE),
        });
    }
    let mut out = Vec::new();
    for core in 0..cores {
        for call in &calls {
            out.push(JoinStep::Call { core, call: *call });
        }
        for slot in frames {
            out.push(JoinStep::Touch { core, slot });
        }
        out.push(JoinStep::Serve { core });
        out.push(JoinStep::Resume { core });
    }
    out
}

#[derive(Default, Debug)]
struct Seen {
    states: usize,
    broken: Option<JoinBroken>,
    waiting: usize,
    busy: usize,
    preempted: usize,
    sealed: usize,
    freed: usize,
    remade: usize,
}

fn note<const K: usize>(seen: &mut Seen, outcome: JoinOutcome, m: &J<K>, start_frame: ObjId) {
    match outcome {
        JoinOutcome::Waiting => seen.waiting += 1,
        JoinOutcome::Busy => seen.busy += 1,
        JoinOutcome::Preempted => seen.preempted += 1,
        _ => {}
    }
    let caps = m.caps();
    if caps.is_sealed(start_frame) {
        seen.sealed += 1;
    }
    if caps.object_kind(start_frame).is_none() {
        seen.freed += 1;
    }
    if caps
        .cap(root(SPARE))
        .ok()
        .flatten()
        .is_some_and(|c| c.obj == start_frame && caps.cap(root(OWNER)).ok().flatten().is_none())
    {
        seen.remade += 1;
    }
}

fn explore(rules: JoinRules, depth: usize) -> Seen {
    let all = steps(2);
    let start = loaded::<2>(rules);
    let start_frame = frame(start.caps());
    let mut seen = Seen::default();
    let mut visited: HashSet<J<2>> = HashSet::new();
    visited.insert(start.clone());
    let mut layer = vec![start];
    for _ in 0..depth {
        let mut next = Vec::new();
        for state in &layer {
            for step in &all {
                let mut m = state.clone();
                let outcome = match m.step(*step) {
                    Err(JoinError::NotEnabled) => {
                        assert!(m == *state, "a step that cannot happen changed the state");
                        continue;
                    }
                    Err(e) => panic!("{e:?} at {step:?} in {state:?}"),
                    Ok(o) => o,
                };
                if matches!(
                    outcome,
                    JoinOutcome::Refused(_) | JoinOutcome::Busy | JoinOutcome::Fault
                ) {
                    assert!(m == *state, "{outcome:?} at {step:?} changed the state");
                }
                note(&mut seen, outcome, &m, start_frame);
                if let Err(b) = m.check() {
                    seen.broken.get_or_insert(b);
                    continue;
                }
                if visited.insert(m.clone()) {
                    next.push(m);
                }
            }
        }
        layer = next;
    }
    seen.states = visited.len();
    eprintln!("{rules:?}, depth {depth}: {seen:?}");
    seen
}

#[test]
fn every_short_interleaving_of_two_cores_keeps_every_invariant() {
    // One step deeper in the long run of the gate.
    let depth = if std::env::var("COLUMEN_FUZZ_STEPS").is_ok() {
        7
    } else {
        6
    };
    let seen = explore(JoinRules::SPEC, depth);
    assert_eq!(seen.broken, None);
    // The interesting cases were reached.
    assert!(seen.waiting > 0 && seen.busy > 0 && seen.preempted > 0);
    assert!(seen.sealed > 0 && seen.freed > 0 && seen.remade > 0);
}

/// The same enumeration with one rule off finds the failure, each rule
/// in turn.
#[test]
fn each_rule_off_is_found_by_the_enumeration() {
    for rules in [
        JoinRules {
            shoot_down: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            linger_blocks: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            destroy_waits: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            dead_waits: false,
            ..JoinRules::SPEC
        },
    ] {
        let seen = explore(rules, 4);
        assert!(seen.broken.is_some(), "{rules:?} {seen:?}");
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

#[test]
fn random_runs_of_three_cores_keep_every_invariant() {
    let all = steps(3);
    let total: usize = std::env::var("COLUMEN_FUZZ_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200_000);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut seen = Seen::default();
    let mut m = loaded::<3>(JoinRules::SPEC);
    let mut start_frame = frame(m.caps());
    for i in 0..total {
        if i % 400 == 0 {
            m = loaded::<3>(JoinRules::SPEC);
            start_frame = frame(m.caps());
        }
        let step = all[(rng.next() % all.len() as u64) as usize];
        let before = m.clone();
        match m.step(step) {
            Err(JoinError::NotEnabled) => assert!(m == before),
            Err(e) => panic!("{e:?} at {step:?} in {before:?}"),
            Ok(outcome) => {
                note(&mut seen, outcome, &m, start_frame);
                if let Err(b) = m.check() {
                    panic!("{b:?} after {step:?} in {before:?}");
                }
            }
        }
    }
    eprintln!("random, {total} steps: {seen:?}");
    assert!(seen.waiting > 0 && seen.busy > 0 && seen.preempted > 0);
    assert!(seen.sealed > 0 && seen.freed > 0);
}
