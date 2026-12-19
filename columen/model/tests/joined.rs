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

type S = State<10, 12>;
type J<const K: usize> = Joined<10, 12, K>;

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
const DEVICE: u16 = 8;
const DEVICE_FRAME: u16 = 9;
const BIG: u32 = u32::MAX;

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

/// The second world: the frame sealed, endorsed and run in the first
/// address space, and another frame that a device writes.
fn exec_world() -> S {
    let mut s = S::boot_full(16).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Frame, 0, &[root(OWNER), root(DEVICE_FRAME)])
        .unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE), root(OTHER_SPACE)])
        .unwrap();
    s.make_dma_domain(u, S::iommu_control_slot(), root(DEVICE))
        .unwrap();
    s.copy(root(OWNER), root(SHARED), Rights::READ).unwrap();
    s.seal(root(OWNER)).unwrap();
    s.endorse(root(OWNER), S::exec_grant_slot(), root(TICKET))
        .unwrap();
    s.map(root(SHARED), root(SPACE), Access::Exec, Some(root(TICKET)))
        .unwrap();
    s.map(root(DEVICE_FRAME), root(DEVICE), Access::Write, None)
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

/// Core 1 runs the sealed frame, and the device writes the other one.
fn exec_loaded<const K: usize>(rules: JoinRules) -> J<K> {
    let mut m = J::<K>::new(exec_world(), rules);
    let touch = JoinStep::Touch {
        core: 1,
        slot: root(SHARED),
    };
    assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
    let device = JoinStep::DeviceTouch {
        slot: root(DEVICE_FRAME),
    };
    assert_eq!(m.step(device), Ok(JoinOutcome::Loaded));
    let f = frame(m.caps());
    assert!(m.holds(1, f, Access::Exec));
    m.check().unwrap();
    m
}

fn delete(slot: u16) -> Call {
    Call::Delete {
        slot: root(slot),
        budget: BIG,
    }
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
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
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

/// Deleting a capability that has a mapping: the capability and the
/// mapping go in one step, the caller waits for the other cores, and the
/// frame's memory is not free before they have answered.
#[test]
fn deleting_a_mapped_capability_waits_and_holds_the_frame() {
    let mut m = loaded::<2>(JoinRules::SPEC);
    let f = frame(m.caps());
    assert_eq!(call(&mut m, 0, delete(SHARED)), JoinOutcome::Waiting);
    assert!(!m.caps().holds(root(SHARED)));
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(call(&mut m, 0, delete(OWNER)), JoinOutcome::Done);
    assert_eq!(m.caps().object_kind(f), None);
    m.check().unwrap();
}

#[test]
fn a_frame_is_held_while_a_core_can_still_reach_it() {
    let mut m = loaded::<3>(JoinRules::SPEC);
    let f = frame(m.caps());
    assert_eq!(call(&mut m, 0, UNMAP), JoinOutcome::Waiting);
    // Every capability to the frame goes, and the calls are not held up.
    assert_eq!(call(&mut m, 2, delete(SHARED)), JoinOutcome::Done);
    assert_eq!(call(&mut m, 2, delete(OWNER)), JoinOutcome::Done);
    // The object is still there, and so its memory cannot be made into
    // anything else: core 1 can still write it.
    assert_eq!(m.caps().object_kind(f), Some(Kind::Frame));
    assert!(m.holds(1, f, Access::Write));
    m.check().unwrap();
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    assert_eq!(m.caps().object_kind(f), Some(Kind::Frame));
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.caps().object_kind(f), None);
    m.check().unwrap();

    let mut m = loaded::<3>(JoinRules {
        hold_frames: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, UNMAP), JoinOutcome::Waiting);
    assert_eq!(call(&mut m, 2, delete(SHARED)), JoinOutcome::Done);
    assert_eq!(call(&mut m, 2, delete(OWNER)), JoinOutcome::Done);
    assert_eq!(m.check(), Err(JoinBroken::FreedFrame));
}

/// Review finding C23-1: a cell that maps its copy again each time the
/// owner's revoke has removed the mapping does not keep the frame. The
/// copy is gone in the revoke's first step.
#[test]
fn a_revoke_cannot_be_kept_going_by_mapping_again() {
    let mut m = loaded::<2>(JoinRules::SPEC);
    let revoke = Call::Revoke {
        slot: root(OWNER),
        budget: BIG,
    };
    assert_eq!(call(&mut m, 0, revoke), JoinOutcome::Waiting);
    assert!(!m.caps().holds(root(SHARED)));
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    let again = Call::Map {
        frame: root(SHARED),
        space: root(SPACE),
        access: Access::Write,
        grant: None,
    };
    assert_eq!(
        call(&mut m, 1, again),
        JoinOutcome::Refused(Error::EmptySlot)
    );
    // Nothing is left to revoke.
    assert_eq!(call(&mut m, 0, revoke), JoinOutcome::Done);
    assert!(m.is_quiescent());
    m.check().unwrap();
}

/// Destroying an address space is one record for all of it, and what
/// was mapped there goes on counting until that record is answered
/// (the rule of review finding C20-1, for an address space).
#[test]
fn a_mapping_into_a_destroyed_address_space_waits_for_its_record() {
    let destroy = delete(SPACE);
    let mut m = loaded::<3>(JoinRules::SPEC);
    let f = frame(m.caps());
    assert_eq!(call(&mut m, 0, destroy), JoinOutcome::Waiting);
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
    assert_eq!(call(&mut m, 2, delete(SHARED)), JoinOutcome::Preempted);
    assert!(m.caps().holds(root(SHARED)));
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

/// A revoke that removes more mappings than a record names does as much
/// as fits, waits, and is made again. Two copies that map the frame
/// alike in one address space are two mappings (review finding C23-2).
#[test]
fn a_revoke_removes_mappings_a_batch_at_a_time() {
    let mut s = world();
    for slot in [6, 7, 8] {
        s.copy(root(OWNER), root(slot), Rights::READ).unwrap();
        s.map(root(slot), root(OTHER_SPACE), Access::Read, None)
            .unwrap();
    }
    let mut m = J::<2>::new(s, JoinRules::SPEC);
    let revoke = Call::Revoke {
        slot: root(OWNER),
        budget: BIG,
    };
    let mut rounds = 0;
    for _ in 0..8 {
        match call(&mut m, 0, revoke) {
            JoinOutcome::Waiting => {
                rounds += 1;
                m.check().unwrap();
                m.step(JoinStep::Serve { core: 1 }).unwrap();
                if m.step(JoinStep::Resume { core: 0 }) == Ok(JoinOutcome::Done) {
                    break;
                }
            }
            JoinOutcome::Done => break,
            JoinOutcome::Preempted => {}
            other => panic!("{other:?}"),
        }
    }
    // Four mappings, two to a record.
    assert_eq!(rounds, 2);
    assert!(!m.caps().holds(root(SHARED)) && !m.caps().holds(root(8)));
    assert_eq!(call(&mut m, 0, revoke), JoinOutcome::Done);
    m.check().unwrap();
}

/// Review finding C23-3: a device's translation is forgotten when the
/// IOMMU has answered, not before, and the frame is held until then.
#[test]
fn a_device_mapping_waits_for_the_iommu() {
    let gone = |m: &J<2>, f| m.caps().object_kind(f).is_none();
    let mut m = exec_loaded::<2>(JoinRules::SPEC);
    let f = m.caps().cap(root(DEVICE_FRAME)).unwrap().unwrap().obj;
    assert!(m.device_holds(f, Access::Write));
    assert_eq!(call(&mut m, 0, delete(DEVICE_FRAME)), JoinOutcome::Waiting);
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    // Every core has answered; the IOMMU has not.
    assert_eq!(
        m.step(JoinStep::Resume { core: 0 }),
        Err(JoinError::NotEnabled)
    );
    assert!(m.device_holds(f, Access::Write) && !gone(&m, f));
    m.check().unwrap();
    m.step(JoinStep::IommuServe).unwrap();
    assert!(!m.device_holds(f, Access::Write));
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert!(gone(&m, f));
    m.check().unwrap();

    let mut m = exec_loaded::<2>(JoinRules {
        iommu_answers: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, delete(DEVICE_FRAME)), JoinOutcome::Waiting);
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.check(), Err(JoinBroken::FreedFrame));
}

/// The exec side of the waiting rule: a frame that a core still runs
/// through its TLB is not mapped writable.
#[test]
fn a_writable_map_is_held_back_while_a_core_can_still_run_the_frame() {
    let mut s = world();
    s.unmap(root(SHARED)).unwrap();
    let grant = S::exec_grant_slot();
    s.bind_grant(grant, root(SPACE), root(TICKET)).unwrap();
    s.map(root(OWNER), root(SPACE), Access::Exec, Some(root(TICKET)))
        .unwrap();
    for rules in [
        JoinRules::SPEC,
        JoinRules {
            linger_blocks: false,
            ..JoinRules::SPEC
        },
    ] {
        let mut m = J::<3>::new(s.clone(), rules);
        let touch = JoinStep::Touch {
            core: 1,
            slot: root(OWNER),
        };
        assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
        let unmap = Call::Unmap { frame: root(OWNER) };
        assert_eq!(call(&mut m, 0, unmap), JoinOutcome::Waiting);
        let write = Call::Map {
            frame: root(SHARED),
            space: root(OTHER_SPACE),
            access: Access::Write,
            grant: None,
        };
        if rules.linger_blocks {
            assert_eq!(call(&mut m, 2, write), JoinOutcome::Busy);
            m.check().unwrap();
        } else {
            assert_eq!(call(&mut m, 2, write), JoinOutcome::Done);
            assert_eq!(m.check(), Err(JoinBroken::WritableAndExecutable));
        }
    }
}

/// Review finding C24-1: while a revoker waits, the memory its frames
/// lay in is not free yet. A `Retype` from it is told "busy", not that
/// the memory is full, and goes through once the revoker is done.
#[test]
fn memory_about_to_be_free_reads_as_busy() {
    const CHILD: u16 = 6;
    const FRAME: u16 = 7;
    const NEW: u16 = 8;
    let mut s = S::boot_full(16).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Untyped, 12, &[root(CHILD)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    s.retype(root(CHILD), Kind::Frame, 0, &[root(FRAME)])
        .unwrap();
    s.map(root(FRAME), root(SPACE), Access::Write, None)
        .unwrap();
    let mut m = J::<2>::new(s, JoinRules::SPEC);
    let touch = JoinStep::Touch {
        core: 1,
        slot: root(FRAME),
    };
    assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
    let revoke = Call::Revoke {
        slot: root(CHILD),
        budget: BIG,
    };
    assert_eq!(call(&mut m, 0, revoke), JoinOutcome::Waiting);
    let retype = Call::Retype {
        untyped: root(CHILD),
        kind: Kind::Frame,
        size_bits: 0,
        dst: root(NEW),
    };
    assert_eq!(call(&mut m, 1, retype), JoinOutcome::Busy);
    m.check().unwrap();
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(call(&mut m, 1, retype), JoinOutcome::Done);
    // And really full is still "no memory".
    let more = Call::Retype {
        untyped: root(CHILD),
        kind: Kind::Frame,
        size_bits: 0,
        dst: root(9),
    };
    assert_eq!(call(&mut m, 1, more), JoinOutcome::Refused(Error::NoMemory));
    m.check().unwrap();
}

fn slots() -> [SlotRef; 8] {
    [
        OWNER,
        SHARED,
        SPACE,
        OTHER_SPACE,
        SPARE,
        TICKET,
        DEVICE,
        DEVICE_FRAME,
    ]
    .map(root)
}

fn steps(cores: usize) -> Vec<JoinStep> {
    let mut calls = Vec::new();
    let frames = [root(OWNER), root(SHARED), root(SPARE), root(DEVICE_FRAME)];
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
        calls.push(Call::Map {
            frame: f,
            space: root(DEVICE),
            access: Access::Write,
            grant: None,
        });
        calls.push(Call::Unmap { frame: f });
        calls.push(Call::Seal { frame: f });
    }
    for slot in slots() {
        calls.push(Call::Delete { slot, budget: BIG });
    }
    // With the smallest budget too: a revoke or a destruction part done
    // meets the cores (review finding C23-4).
    for budget in [1, BIG] {
        calls.push(Call::Revoke {
            slot: root(OWNER),
            budget,
        });
        calls.push(Call::Revoke {
            slot: S::BOOT_UNTYPED_SLOT,
            budget,
        });
    }
    calls.push(Call::Delete {
        slot: S::ROOT_CNODE_SLOT,
        budget: 1,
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
    for slot in frames {
        out.push(JoinStep::DeviceTouch { slot });
    }
    out.push(JoinStep::IommuServe);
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
    /// A `Delete` or `Revoke` that had to wait and left as many
    /// capabilities as it found: it could be made to go round.
    no_progress: usize,
}

fn capabilities(s: &S) -> usize {
    (0..10u16)
        .flat_map(|o| {
            (0..12u16).map(move |i| SlotRef {
                cnode: ObjId(o),
                index: i,
            })
        })
        .filter(|r| s.holds(*r))
        .count()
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

fn explore(rules: JoinRules, depth: usize, start: J<2>) -> Seen {
    let all = steps(2);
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
                // A removing call that waits has done work that cannot
                // be undone: fewer capabilities than before.
                if outcome == JoinOutcome::Waiting
                    && matches!(
                        step,
                        JoinStep::Call {
                            call: Call::Delete { .. } | Call::Revoke { .. },
                            ..
                        }
                    )
                    && capabilities(m.caps()) >= capabilities(state.caps())
                {
                    seen.no_progress += 1;
                }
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

fn depth() -> usize {
    // One step deeper in the long run of the gate.
    if std::env::var("COLUMEN_FUZZ_STEPS").is_ok() {
        6
    } else {
        5
    }
}

#[test]
fn every_short_interleaving_of_two_cores_keeps_every_invariant() {
    let seen = explore(JoinRules::SPEC, depth(), loaded(JoinRules::SPEC));
    assert_eq!(seen.broken, None);
    assert_eq!(seen.no_progress, 0);
    // The interesting cases were reached.
    assert!(seen.waiting > 0 && seen.busy > 0 && seen.preempted > 0);
    assert!(seen.sealed > 0 && seen.freed > 0 && seen.remade > 0);
}

/// From the second world: a sealed frame that a core runs, and a frame
/// that a device writes.
#[test]
fn every_short_interleaving_with_code_and_a_device_keeps_every_invariant() {
    let seen = explore(JoinRules::SPEC, depth(), exec_loaded(JoinRules::SPEC));
    assert_eq!(seen.broken, None);
    assert_eq!(seen.no_progress, 0);
    assert!(seen.waiting > 0 && seen.busy > 0 && seen.preempted > 0);
    assert!(seen.freed > 0);
}

/// The same enumeration with one rule off finds the failure, each rule
/// in turn.
#[test]
fn each_rule_off_is_found_by_the_enumeration() {
    let off = [
        JoinRules {
            shoot_down: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            linger_blocks: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            hold_frames: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            dead_waits: false,
            ..JoinRules::SPEC
        },
    ];
    for rules in off {
        let seen = explore(rules, 4, loaded(rules));
        assert!(seen.broken.is_some(), "{rules:?} {seen:?}");
    }
    let rules = JoinRules {
        iommu_answers: false,
        ..JoinRules::SPEC
    };
    let seen = explore(rules, 4, exec_loaded(rules));
    assert!(seen.broken.is_some(), "{rules:?} {seen:?}");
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
            m = if i % 800 == 0 {
                loaded::<3>(JoinRules::SPEC)
            } else {
                exec_loaded::<3>(JoinRules::SPEC)
            };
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
