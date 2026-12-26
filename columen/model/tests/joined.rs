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
    Progress, Rights, SlotRef, State,
};

type S = State<14, 16>;
type J<const K: usize> = Joined<14, 16, K>;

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
/// In the worlds with two levels of tables: the lower table.
const LOWER: u16 = TICKET;
const DEVICE: u16 = 8;
/// In the world with three levels of tables, the table at the bottom.
const BOTTOM: u16 = DEVICE;
const DEVICE_FRAME: u16 = 9;
/// The page tables of `SPACE`, `OTHER_SPACE` and `DEVICE`.
const TABLE: u16 = 10;
const OTHER_TABLE: u16 = 11;
const DEVICE_TABLE: u16 = 12;
/// The device, where the kernel puts it at boot.
const GROUP: u16 = 13;
const BIG: u32 = u32::MAX;

/// Make a page table and install it.
fn table(s: &mut S, slot: u16, space: u16) {
    s.retype(S::BOOT_UNTYPED_SLOT, Kind::PageTable, 0, &[root(slot)])
        .unwrap();
    s.map_table(root(slot), root(space)).unwrap();
}

/// A frame with its owner's capability and a read-write copy, two
/// address spaces, and the copy mapped writable in the first.
fn world() -> S {
    let mut s = S::boot_full(16).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Frame, 0, &[root(OWNER)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE), root(OTHER_SPACE)])
        .unwrap();
    table(&mut s, TABLE, SPACE);
    table(&mut s, OTHER_TABLE, OTHER_SPACE);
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
    let mut s = S::boot_full(16).unwrap().with_groups(1).unwrap();
    assert_eq!(s.group_slot(0), Some(root(GROUP)));
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Frame, 0, &[root(OWNER), root(DEVICE_FRAME)])
        .unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE), root(OTHER_SPACE)])
        .unwrap();
    s.make_dma_domain(u, S::iommu_control_slot(), root(DEVICE))
        .unwrap();
    table(&mut s, TABLE, SPACE);
    table(&mut s, OTHER_TABLE, OTHER_SPACE);
    table(&mut s, DEVICE_TABLE, DEVICE);
    s.copy(root(OWNER), root(SHARED), Rights::READ).unwrap();
    s.seal(root(OWNER)).unwrap();
    s.endorse(root(OWNER), S::exec_grant_slot(), root(TICKET))
        .unwrap();
    s.map(root(SHARED), root(SPACE), Access::Exec, Some(root(TICKET)))
        .unwrap();
    s.map(root(DEVICE_FRAME), root(DEVICE), Access::Write, None)
        .unwrap();
    // The one device of the machine is attached to the domain.
    s.attach(root(DEVICE), root(GROUP)).unwrap();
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
    // Removing it is not put off: it is removed like a live mapping,
    // with a record of the remover's own, and the frame is held.
    let mut gone = m.clone();
    assert_eq!(call(&mut gone, 2, delete(SHARED)), JoinOutcome::Waiting);
    assert!(!gone.caps().holds(root(SHARED)));
    gone.check().unwrap();
    assert_eq!(call(&mut m, 2, UNMAP), JoinOutcome::Waiting);
    assert_eq!(m.caps().mapping(root(SHARED)), Ok(None));
    m.check().unwrap();
    // No writer is recorded now, and core 1 still writes: "busy".
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    m.step(JoinStep::Serve { core: 0 }).unwrap();
    assert_eq!(
        m.step(JoinStep::Call {
            core: 0,
            call: SEAL
        }),
        Err(JoinError::NotEnabled)
    );
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert!(!m.holds(1, f, Access::Write));
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.step(JoinStep::Resume { core: 2 }), Ok(JoinOutcome::Done));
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

/// The record's room is for everything it names, not for mappings
/// alone: a revoke of the memory that two address spaces, their tables
/// and a mapping were made from stops after the step that fills its
/// record, each time, and never names more than there is room for
/// (columen-core.md §4c; the kernel writes its record as it works).
#[test]
fn a_revoke_stops_when_its_record_is_full_of_whatever_it_names() {
    let mut m = J::<2>::new(world(), JoinRules::SPEC);
    let f = frame(m.caps());
    let revoke = Call::Revoke {
        slot: S::BOOT_UNTYPED_SLOT,
        budget: BIG,
    };
    let (mut rounds, mut named) = (0, 0);
    for _ in 0..16 {
        match call(&mut m, 0, revoke) {
            JoinOutcome::Waiting => {
                rounds += 1;
                let weight = m.record_weight(0).unwrap();
                assert!(weight <= columen_model::RECORD_ROOM, "{weight}");
                named += weight;
                m.check().unwrap();
                m.step(JoinStep::Serve { core: 1 }).unwrap();
                match m.step(JoinStep::Resume { core: 0 }) {
                    Ok(JoinOutcome::Done) => break,
                    // Stopped for a full record, with more to do.
                    Ok(JoinOutcome::Preempted) => {
                        assert!(weight >= columen_model::RECORD_FULL);
                    }
                    other => panic!("{other:?}"),
                }
            }
            JoinOutcome::Done => break,
            other => panic!("{other:?}"),
        }
    }
    // One mapping, two tables each with its address space, and the two
    // address spaces as they go: more than one record holds.
    assert!(rounds >= 2, "{rounds}");
    assert!(named >= 5, "{named}");
    assert_eq!(m.caps().object_kind(f), None);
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

/// Review finding C-K5a-6. The IOMMU reports how far it has come by the
/// serial number of a record, and that answers the record and every
/// older one, never a newer one: its commands for the newer record may
/// not have run. With the rule off, a report can answer the newer record
/// alone, and the invariant says so.
#[test]
fn the_iommu_answers_up_to_the_record_it_reports() {
    let scene = |rules| {
        let mut m = exec_loaded::<2>(rules);
        assert_eq!(call(&mut m, 0, delete(DEVICE_FRAME)), JoinOutcome::Waiting);
        assert_eq!(call(&mut m, 1, delete(DEVICE)), JoinOutcome::Waiting);
        m.check().unwrap();
        let (older, newer) = (m.serial_of(0).unwrap(), m.serial_of(1).unwrap());
        assert!(older < newer);
        (m, older, newer)
    };
    let (mut m, older, newer) = scene(JoinRules::SPEC);
    for core in 0..2 {
        m.step(JoinStep::Serve { core }).unwrap();
    }
    m.step(JoinStep::IommuServeTo { serial: older }).unwrap();
    m.check().unwrap();
    assert!(m.waits_for(1, None) && !m.waits_for(0, None));
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(
        m.step(JoinStep::Resume { core: 1 }),
        Err(JoinError::NotEnabled)
    );
    // Nothing waits for the older report a second time.
    assert_eq!(
        m.step(JoinStep::IommuServeTo { serial: older }),
        Err(JoinError::NotEnabled)
    );
    m.step(JoinStep::IommuServeTo { serial: newer }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 1 }), Ok(JoinOutcome::Done));
    m.check().unwrap();

    // The newer report answers the older record too.
    let (mut m, _, newer) = scene(JoinRules::SPEC);
    m.step(JoinStep::IommuServeTo { serial: newer }).unwrap();
    assert!(!m.waits_for(0, None) && !m.waits_for(1, None));
    m.check().unwrap();

    let rules = JoinRules {
        answer_in_order: false,
        ..JoinRules::SPEC
    };
    let (mut m, _, newer) = scene(rules);
    m.step(JoinStep::IommuServeTo { serial: newer }).unwrap();
    assert_eq!(m.check(), Err(JoinBroken::AnswerOrder));
}

/// Kernel spec §5.5 rule 8 (review finding C19-1): a pointer to a page
/// table is remembered by the cores like a translation. Taking even an
/// empty table out waits for every core, and until then the table goes
/// in nowhere else.
#[test]
fn a_table_taken_out_goes_in_nowhere_until_every_core_has_forgotten_it() {
    // The other address space has no table, so the first one's would fit.
    let mut s = world();
    s.unmap_table(root(OTHER_TABLE)).unwrap();
    let start = |rules: JoinRules| {
        let mut m = J::<3>::new(s.clone(), rules);
        let touch = JoinStep::Touch {
            core: 1,
            slot: root(SHARED),
        };
        assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
        // Empty the table; core 1 still remembers where it is.
        assert_eq!(call(&mut m, 0, UNMAP), JoinOutcome::Waiting);
        m.step(JoinStep::Serve { core: 1 }).unwrap();
        m.step(JoinStep::Serve { core: 2 }).unwrap();
        assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
        m.check().unwrap();
        m
    };
    let out = Call::UnmapTable { table: root(TABLE) };
    let elsewhere = Call::MapTable {
        table: root(TABLE),
        space: root(OTHER_SPACE),
    };
    let read = Call::Map {
        frame: root(OWNER),
        space: root(OTHER_SPACE),
        access: Access::Read,
        grant: None,
    };
    let through_the_pointer = JoinStep::CachedTouch {
        core: Some(1),
        slot: root(OWNER),
    };

    let mut m = start(JoinRules::SPEC);
    assert_eq!(call(&mut m, 0, out), JoinOutcome::Waiting);
    m.check().unwrap();
    assert_eq!(call(&mut m, 2, elsewhere), JoinOutcome::Busy);
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    assert_eq!(call(&mut m, 2, elsewhere), JoinOutcome::Busy);
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(call(&mut m, 2, elsewhere), JoinOutcome::Done);
    assert_eq!(call(&mut m, 2, read), JoinOutcome::Done);
    // Core 1 forgot the pointer when it answered.
    assert_eq!(m.step(through_the_pointer), Ok(JoinOutcome::Fault));
    m.check().unwrap();

    // Without the hold, the table is another address space's while core
    // 1 still walks through it for the first: what is mapped for the one
    // is reachable in the other.
    let mut m = start(JoinRules {
        hold_tables: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, out), JoinOutcome::Waiting);
    assert_eq!(call(&mut m, 2, elsewhere), JoinOutcome::Done);
    assert_eq!(m.check(), Err(JoinBroken::StaleWalk));
    assert_eq!(call(&mut m, 2, read), JoinOutcome::Done);
    assert_eq!(m.step(through_the_pointer), Ok(JoinOutcome::Loaded));
    assert!(m.holds(1, frame(m.caps()), Access::Read));

    // Without the invalidation nobody is told at all.
    let mut m = start(JoinRules {
        table_shoot_down: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, out), JoinOutcome::Done);
    assert_eq!(m.check(), Err(JoinBroken::StaleWalk));
}

/// Deleting the last capability to a table cannot be refused. The table
/// comes out at once with what is mapped in it, its memory stays until
/// every core has answered, and what was mapped beneath it is let go of
/// only then (review finding C20-1).
#[test]
fn a_deleted_table_keeps_its_memory_until_every_core_has_forgotten_it() {
    let touch = |core| JoinStep::Touch {
        core,
        slot: root(SHARED),
    };
    let through_the_pointer = JoinStep::CachedTouch {
        core: Some(1),
        slot: root(SHARED),
    };
    let mut m = loaded::<3>(JoinRules::SPEC);
    let f = frame(m.caps());
    let table = m.caps().cap(root(TABLE)).unwrap().unwrap().obj;
    assert_eq!(call(&mut m, 0, delete(TABLE)), JoinOutcome::Waiting);
    m.check().unwrap();
    // No capability, and still a page table: nothing else is made of it.
    assert!(!m.caps().holds(root(TABLE)));
    assert_eq!(m.caps().object_kind(table), Some(Kind::PageTable));
    // A walk from the root finds nothing; core 1 does not walk from the
    // root, and still writes the frame.
    assert_eq!(m.step(touch(2)), Ok(JoinOutcome::Fault));
    assert_eq!(m.step(through_the_pointer), Ok(JoinOutcome::Loaded));
    assert!(m.holds(1, f, Access::Write));
    m.check().unwrap();
    // So the frame is not sealed: the mapping still counts.
    assert_eq!(
        call(&mut m, 2, SEAL),
        JoinOutcome::Refused(Error::MappingConflict)
    );
    // Its capability can be deleted at once, all the same. The frame
    // object stays, held by the deleter's own record.
    let mut gone = m.clone();
    assert_eq!(call(&mut gone, 2, delete(SHARED)), JoinOutcome::Waiting);
    assert_eq!(call(&mut gone, 1, delete(OWNER)), JoinOutcome::Done);
    assert_eq!(gone.caps().object_kind(f), Some(Kind::Frame));
    gone.check().unwrap();
    // Unmapped while core 1 can still write: the unmap waits for core 1
    // like any other, and a seal is told "busy" meanwhile.
    assert_eq!(call(&mut m, 2, UNMAP), JoinOutcome::Waiting);
    assert_eq!(call(&mut m, 1, SEAL), JoinOutcome::Busy);
    m.check().unwrap();
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    m.step(JoinStep::Serve { core: 0 }).unwrap();
    assert!(!m.holds(1, f, Access::Write));
    assert_eq!(m.step(through_the_pointer), Ok(JoinOutcome::Fault));
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.caps().object_kind(table), None);
    assert_eq!(m.step(JoinStep::Resume { core: 2 }), Ok(JoinOutcome::Done));
    assert_eq!(call(&mut m, 2, SEAL), JoinOutcome::Done);
    m.check().unwrap();

    // Without the hold the table's memory is free while core 1 walks it.
    let mut m = loaded::<3>(JoinRules {
        hold_tables: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, delete(TABLE)), JoinOutcome::Waiting);
    assert_eq!(m.check(), Err(JoinBroken::FreedTable));

    // Without the invalidation the frame can be sealed under core 1.
    let mut m = loaded::<3>(JoinRules {
        table_shoot_down: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, delete(TABLE)), JoinOutcome::Done);
    assert!(m.check().is_err());
    assert_eq!(call(&mut m, 2, UNMAP), JoinOutcome::Done);
    assert_eq!(call(&mut m, 2, SEAL), JoinOutcome::Done);
    assert!(m.holds(1, f, Access::Write));
}

/// The root table of an address space is part of its object. A core
/// that has not answered the destruction may still be walking from it,
/// so the object stays, with no capability, until every core has: its
/// memory is not made into something a cell could fill with entries of
/// its own choosing.
#[test]
fn a_destroyed_address_space_keeps_its_memory_until_every_core_has_answered() {
    let mut m = loaded::<3>(JoinRules::SPEC);
    let space = m.caps().cap(root(SPACE)).unwrap().unwrap().obj;
    assert_eq!(call(&mut m, 0, delete(SPACE)), JoinOutcome::Waiting);
    assert!(!m.caps().holds(root(SPACE)));
    assert_eq!(m.caps().object_kind(space), Some(Kind::AddressSpace));
    m.check().unwrap();
    // Nothing can be done with it: no capability names it, and its table
    // is out.
    assert_eq!(m.caps().table_of(space), None);
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    assert_eq!(m.caps().object_kind(space), Some(Kind::AddressSpace));
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.caps().object_kind(space), None);
    m.check().unwrap();

    let mut m = loaded::<3>(JoinRules {
        hold_spaces: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, delete(SPACE)), JoinOutcome::Waiting);
    assert_eq!(m.caps().object_kind(space), None);
    assert_eq!(m.check(), Err(JoinBroken::FreedSpace));
}

/// Review finding C25-1 (probe p20) and what followed from it. A call
/// that takes a frame back is never told to come back later: not while
/// the record of the table its mapping was under is unanswered, and not
/// while the owner of the address space keeps other records going by
/// putting empty tables in and taking them out. If it were, the cell
/// being reclaimed would decide whether the reclaim ever finishes, by
/// mapping again between the rounds.
#[test]
fn nothing_a_cell_does_with_its_tables_holds_back_a_revoke() {
    const TA: u16 = 13;
    let mut s = world();
    s.retype(S::BOOT_UNTYPED_SLOT, Kind::PageTable, 0, &[root(TA)])
        .unwrap();
    let mut m = J::<3>::new(s, JoinRules::SPEC);
    let touch = JoinStep::Touch {
        core: 2,
        slot: root(SHARED),
    };
    assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
    let f = frame(m.caps());
    let revoke = Call::Revoke {
        slot: root(OWNER),
        budget: BIG,
    };
    // The cell deletes its table: the shared mapping leads nowhere, and
    // core 2 has not been told yet.
    assert_eq!(call(&mut m, 1, delete(TABLE)), JoinOutcome::Waiting);
    // The memory manager revokes at once. The copy is gone in this very
    // step, so there is nothing left for the cell to map again.
    assert_eq!(call(&mut m, 0, revoke), JoinOutcome::Waiting);
    assert!(!m.caps().holds(root(SHARED)));
    m.check().unwrap();
    // The cell goes on with its tables on the core it has left.
    let table = root(TA);
    let space = root(SPACE);
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    assert!(!m.holds(2, f, Access::Write));
    assert_eq!(
        call(&mut m, 2, Call::MapTable { table, space }),
        JoinOutcome::Done
    );
    assert_eq!(
        call(&mut m, 2, Call::UnmapTable { table }),
        JoinOutcome::Waiting
    );
    m.check().unwrap();
    // The revoke ends when its own record is answered, whatever else is
    // unanswered. A waiting core answers too, and answers before it
    // retires its own record (review finding C-K5-4).
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(
        m.step(JoinStep::Resume { core: 0 }),
        Err(JoinError::NotEnabled)
    );
    m.step(JoinStep::Serve { core: 0 }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert!(m.is_waiting(2));
    // The owner's capability is all that is left, and the frame is its
    // owner's to seal or free.
    assert_eq!(call(&mut m, 0, SEAL), JoinOutcome::Done);
    assert_eq!(call(&mut m, 0, delete(OWNER)), JoinOutcome::Done);
    assert_eq!(m.caps().object_kind(f), None);
    m.check().unwrap();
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
    // Room for one frame and its header, and no second frame.
    s.retype(u, Kind::Untyped, 13, &[root(CHILD)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    s.retype(root(CHILD), Kind::Frame, 0, &[root(FRAME)])
        .unwrap();
    table(&mut s, TABLE, SPACE);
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

fn slots() -> [SlotRef; 11] {
    [
        OWNER,
        SHARED,
        SPACE,
        OTHER_SPACE,
        SPARE,
        TICKET,
        DEVICE,
        DEVICE_FRAME,
        TABLE,
        OTHER_TABLE,
        DEVICE_TABLE,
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
    // Tables are taken out and put in, where they were and elsewhere.
    for table in [TABLE, OTHER_TABLE].map(root) {
        calls.push(Call::UnmapTable { table });
        for space in [SPACE, OTHER_SPACE, DEVICE].map(root) {
            calls.push(Call::MapTable { table, space });
        }
    }
    calls.push(Call::MapTable {
        table: root(SPARE),
        space: root(SPACE),
    });
    // One level down: a table into the top table of a space and out
    // again, and a mapping through it.
    calls.push(Call::UnmapTable { table: root(LOWER) });
    for space in [SPACE, OTHER_SPACE].map(root) {
        calls.push(Call::MapLowerTable {
            table: root(LOWER),
            space,
        });
    }
    calls.push(Call::MapTable {
        table: root(LOWER),
        space: root(OTHER_SPACE),
    });
    calls.push(Call::MapUnder {
        frame: root(SHARED),
        space: root(SPACE),
        under: root(LOWER),
    });
    // Two levels down, in the world that has a table there (C38-2).
    calls.push(Call::UnmapTable {
        table: root(BOTTOM),
    });
    calls.push(Call::MapTableUnder {
        table: root(BOTTOM),
        space: root(SPACE),
        under: root(LOWER),
    });
    calls.push(Call::MapUnder {
        frame: root(SHARED),
        space: root(SPACE),
        under: root(BOTTOM),
    });
    // Memory comes back as new objects.
    for kind in [Kind::Frame, Kind::AddressSpace, Kind::PageTable] {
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
            out.push(JoinStep::CachedTouch {
                core: Some(core),
                slot,
            });
        }
        out.push(JoinStep::Serve { core });
        out.push(JoinStep::Resume { core });
    }
    for slot in frames {
        out.push(JoinStep::DeviceTouch { slot });
        out.push(JoinStep::CachedTouch { core: None, slot });
    }
    out.push(JoinStep::IommuServe);
    // The IOMMU reports the oldest record that waits for it and no
    // newer one (`oldest_first` puts the serial number in).
    out.push(JoinStep::IommuServeTo { serial: 0 });
    out
}

/// A report by the IOMMU of the oldest record that waits for it; any
/// other step as it is.
fn oldest_first<const K: usize>(m: &J<K>, step: JoinStep) -> JoinStep {
    match step {
        JoinStep::IommuServeTo { .. } => {
            let serial = (0..K)
                .filter(|core| m.waits_for(*core, None))
                .filter_map(|core| m.serial_of(core))
                .min();
            JoinStep::IommuServeTo {
                serial: serial.unwrap_or(0),
            }
        }
        other => other,
    }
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
    /// A `Retype` that answered "make the call again".
    zeroing: usize,
    /// Of those, the ones after which no more of the untyped object's
    /// memory was zero than before: the caller could go round for ever.
    zero_idle: usize,
    /// Steps taken while a revoke was part done.
    mid_revoke: usize,
    /// Of those, steps other than the revoke's own after which it had
    /// more to remove than before.
    revoke_grew: usize,
    /// Rounds of a part-done revoke that removed nothing and did not
    /// finish.
    revoke_idle: usize,
    /// Rounds of a revoke that met a CNode in the middle of its
    /// destruction.
    met_zombie: usize,
    /// A lower table whose capability went while a core could still
    /// remember a pointer to it: the table object stayed, joined to
    /// the record of the removal above.
    lower_kept: usize,
    /// An install of a lower table told "busy".
    lower_busy: usize,
    /// A table taken out with the caller waiting, a `MapTable` told
    /// "busy", and a translation loaded through a remembered pointer.
    tables_out: usize,
    table_busy: usize,
    cached: usize,
    /// A `Delete`, `Revoke` or `Unmap` that was held back and is still
    /// held back when every record there was has been answered.
    stuck: usize,
    /// A step after which a call is held back by a record that did not
    /// hold it back before, and how often a watched call was held back.
    new_blocker: usize,
    held_back: usize,
    /// A `Delete`, `Revoke` or `Unmap` told "busy", or "preempted" with
    /// nothing done.
    put_off: usize,
}

fn every_slot() -> impl Iterator<Item = SlotRef> {
    (0..14u16).flat_map(|o| {
        (0..16u16).map(move |i| SlotRef {
            cnode: ObjId(o),
            index: i,
        })
    })
}

/// What a revoke of `slot` has still to do, as a pair compared in order:
/// the steps to take, then the mappings to remove. A step removes a
/// capability or looks at one slot of a CNode being destroyed.
///
/// The capabilities to remove are everything below `slot` in the
/// derivation tree; for every CNode all of whose capabilities are among
/// those, what is inside it, since removing the last one destroys it;
/// and what is below an owner's capability to untyped memory inside such
/// a CNode, since deleting that deletes what was made through it. A
/// CNode to destroy also costs a look at each of its slots not yet looked
/// at, and one step to begin. All of this is counted from the start, whether the destruction
/// has begun or not, so that its beginning changes nothing (review
/// findings C34-1, C35-1).
fn work(s: &S, slot: SlotRef) -> (usize, usize) {
    let below = |top: SlotRef, r: &SlotRef| {
        let mut at = *r;
        for _ in 0..=14 * 16 {
            match s.parent_of(at) {
                Ok(Some(p)) if p == top => return true,
                Ok(Some(p)) => at = p,
                _ => return false,
            }
        }
        false
    };
    let held: Vec<SlotRef> = every_slot().filter(|r| s.holds(*r)).collect();
    let mut mine: Vec<SlotRef> = held.iter().copied().filter(|r| below(slot, r)).collect();
    let mut doomed: Vec<ObjId> = Vec::new();
    loop {
        let mut more: Vec<SlotRef> = Vec::new();
        for r in &mine {
            let Some(cap) = s.held_cap(*r) else { continue };
            if cap.kind == Kind::CNode && !doomed.contains(&cap.obj) {
                let ours = mine
                    .iter()
                    .filter(|m| s.held_cap(**m).is_some_and(|c| c.obj == cap.obj))
                    .count();
                if u32::try_from(ours).ok() == Some(s.caps_to(cap.obj)) {
                    doomed.push(cap.obj);
                    more.extend(held.iter().copied().filter(|h| h.cnode == cap.obj));
                }
            }
            if doomed.contains(&r.cnode)
                && cap.kind == Kind::Untyped
                && cap.rights.contains(Rights::REVOKE)
            {
                more.extend(held.iter().copied().filter(|h| below(*r, h)));
            }
        }
        more.retain(|r| !mine.contains(r));
        more.sort_by_key(|r| (r.cnode.0, r.index));
        more.dedup();
        if more.is_empty() {
            break;
        }
        mine.extend(more);
    }
    // Beginning a destruction is a step of its own: the round that finds
    // the last capability to a CNode only marks it.
    let begun = |c: &ObjId| {
        mine.iter()
            .any(|r| s.is_zombie(*r) == Ok(true) && s.held_cap(*r).is_some_and(|k| k.obj == *c))
    };
    let scans: usize = doomed
        .iter()
        .map(|c| s.slots_to_scan(*c) + usize::from(!begun(c)))
        .sum();
    let mappings = mine
        .iter()
        .filter(|r| s.recorded_mapping(**r).is_some())
        .count();
    (mine.len() + scans, mappings)
}

/// How much of the untyped object named in `slot` is known to be zero.
fn clean(s: &S, slot: SlotRef) -> Option<u64> {
    let cap = s.cap(slot).ok().flatten()?;
    s.obj_view(cap.obj).ok().map(|v| v.clean)
}

fn capabilities(s: &S) -> usize {
    (0..14u16)
        .flat_map(|o| {
            (0..16u16).map(move |i| SlotRef {
                cnode: ObjId(o),
                index: i,
            })
        })
        .filter(|r| s.holds(*r))
        .count()
}

fn note<const K: usize>(
    seen: &mut Seen,
    step: JoinStep,
    outcome: JoinOutcome,
    m: &J<K>,
    start_frame: ObjId,
) {
    let a_table = |slot: SlotRef| [TABLE, OTHER_TABLE, DEVICE_TABLE].map(root).contains(&slot);
    match (step, outcome) {
        (
            JoinStep::Call {
                call: Call::UnmapTable { .. },
                ..
            },
            JoinOutcome::Waiting,
        ) => seen.tables_out += 1,
        (
            JoinStep::Call {
                call: Call::Delete { slot, .. },
                ..
            },
            JoinOutcome::Waiting,
        ) if a_table(slot) => seen.tables_out += 1,
        (
            JoinStep::Call {
                call: Call::MapTable { .. },
                ..
            },
            JoinOutcome::Busy,
        ) => seen.table_busy += 1,
        (JoinStep::CachedTouch { .. }, JoinOutcome::Loaded) => seen.cached += 1,
        _ => {}
    }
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

fn print(m: &J<2>) -> (u64, u64) {
    use std::hash::{Hash, Hasher};
    let mut a = std::collections::hash_map::DefaultHasher::new();
    m.hash(&mut a);
    let mut b = std::collections::hash_map::DefaultHasher::new();
    0x9E37_79B9_7F4A_7C15_u64.hash(&mut b);
    m.hash(&mut b);
    (a.finish(), b.finish())
}

/// The deepest enumerations keep a layer of some gigabytes: one at a time.
static DEEP: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The calls whose waits are watched: the ones that take a frame back
/// or change what may be done with it.
fn watched() -> Vec<Call> {
    let mut calls = vec![
        UNMAP,
        SEAL,
        delete(SHARED),
        delete(OWNER),
        Call::Revoke {
            slot: root(OWNER),
            budget: BIG,
        },
        Call::Revoke {
            slot: S::BOOT_UNTYPED_SLOT,
            budget: BIG,
        },
    ];
    for table in [TABLE, OTHER_TABLE].map(root) {
        calls.push(Call::MapTable {
            table,
            space: root(OTHER_SPACE),
        });
    }
    calls
}

fn explore(rules: JoinRules, depth: usize, start: J<2>) -> Seen {
    explore_with(rules, depth, start, false)
}

/// With `watch`, also the reviewer's check for C25-1, on every edge: a
/// `Delete`, `Revoke` or `Unmap` that is held back is never held back,
/// one step later, by a record that was not already holding it back.
/// Its waits only shrink, so no party can keep it waiting by posting new
/// records while it waits. (A call that is not held back may of course
/// come to be; and the check does not see a rule under which the
/// blockers come one after the other with a gap between them.) It costs several runs of each
/// watched call per edge, so it has its own, shallower enumeration.
fn explore_with(rules: JoinRules, depth: usize, start: J<2>, watch: bool) -> Seen {
    let watched = if watch { watched() } else { Vec::new() };
    let _one_at_a_time = (depth > 5).then(|| DEEP.lock().unwrap_or_else(|e| e.into_inner()));
    let all = steps(2);
    let start_frame = frame(start.caps());
    let lower = start
        .caps()
        .cap(root(LOWER))
        .ok()
        .flatten()
        .filter(|c| c.kind == Kind::PageTable)
        .map(|c| c.obj);
    let mut seen = Seen::default();
    // A state is some tens of kilobytes: the set of those seen keeps two
    // SipHash values of each, taken with different prefixes (about 128
    // bits; two of 10^8 states colliding is of the order of 10^-23). The
    // last layer is checked like every other and then dropped, since
    // nothing is expanded from it.
    let mut visited: HashSet<(u64, u64)> = HashSet::new();
    visited.insert(print(&start));
    let mut layer = vec![start];
    for level in 0..depth {
        let mut next = Vec::new();
        for state in &layer {
            let before: Vec<[Option<u64>; 2]> =
                watched.iter().map(|c| state.held_back_by(*c)).collect();
            for (call, by) in watched.iter().zip(&before) {
                // What the model says holds a call back is what does.
                let blocked = by.iter().any(Option::is_some);
                seen.held_back += usize::from(blocked);
                assert!(
                    !blocked
                        || matches!(
                            call,
                            Call::Seal { .. } | Call::Map { .. } | Call::MapTable { .. }
                        ),
                    "{call:?} is held back by {by:?}"
                );
                for core in 0..2 {
                    let mut m = state.clone();
                    let Ok(outcome) = m.step(JoinStep::Call { core, call: *call }) else {
                        continue;
                    };
                    let waits = matches!(outcome, JoinOutcome::Busy | JoinOutcome::Preempted)
                        && m == *state;
                    assert!(
                        !blocked || waits,
                        "{call:?} is held back by {by:?} and returned {outcome:?}"
                    );
                }
            }
            for step in &all {
                let mut m = state.clone();
                let step = &oldest_first(state, *step);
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
                note(&mut seen, *step, outcome, &m, start_frame);
                if matches!(
                    step,
                    JoinStep::Call {
                        call: Call::Delete { .. } | Call::Revoke { .. } | Call::Unmap { .. },
                        ..
                    }
                ) && matches!(outcome, JoinOutcome::Busy | JoinOutcome::Preempted)
                    && m == *state
                {
                    seen.put_off += 1;
                }
                // A `Retype` that is to be made again has zeroed more of
                // the untyped object, which nothing but the object's own
                // reset takes back (kernel spec §3.4a).
                if let JoinStep::Call {
                    call: Call::Retype { untyped, .. },
                    ..
                } = step
                {
                    if outcome == JoinOutcome::Preempted {
                        seen.zeroing += 1;
                        if clean(m.caps(), *untyped) <= clean(state.caps(), *untyped) {
                            seen.zero_idle += 1;
                        }
                    }
                }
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
                // Two levels: what became of the lower table, if this
                // world has one.
                if let Some(lower) = lower {
                    let there = |j: &J<2>| j.caps().object_kind(lower) == Some(Kind::PageTable);
                    let named = |j: &J<2>| j.caps().caps_to(lower) != 0;
                    if named(state) && !named(&m) && there(&m) {
                        seen.lower_kept += 1;
                    }
                    if outcome == JoinOutcome::Busy
                        && matches!(
                            step,
                            JoinStep::Call {
                                call: Call::MapLowerTable { .. },
                                ..
                            }
                        )
                    {
                        seen.lower_busy += 1;
                    }
                }
                // A revoke part done: no step of any core gives it more
                // to do, and each further round of it takes something
                // away or ends it. So the rounds a revoke needs are
                // bounded by what was below it when it began, whatever
                // the other cores do in between (C1-1, for several cores).
                for slot in every_slot() {
                    if state.caps().is_revoking(slot) != Ok(true) {
                        continue;
                    }
                    seen.mid_revoke += 1;
                    let still = m.caps().is_revoking(slot) == Ok(true);
                    let (was, is) = (work(state.caps(), slot), work(m.caps(), slot));
                    let own = matches!(
                        step,
                        JoinStep::Call { call: Call::Revoke { slot: s, .. }, .. } if *s == slot
                    );
                    // Capabilities only: a frame capability below may be
                    // mapped meanwhile, but its mapping goes in the same
                    // step as the capability, so that is no further round.
                    if still && is.0 > was.0 {
                        seen.revoke_grew += 1;
                    }
                    if own && !matches!(outcome, JoinOutcome::Refused(_)) {
                        if still && is >= was {
                            seen.revoke_idle += 1;
                        }
                        if every_slot().any(|r| state.caps().is_zombie(r) == Ok(true)) {
                            seen.met_zombie += 1;
                        }
                    }
                }
                // A removing call that is held back waits for records
                // that exist now: once they are answered it gets through.
                if let (
                    JoinStep::Call {
                        core,
                        call:
                            call @ (Call::Delete { .. } | Call::Revoke { .. } | Call::Unmap { .. }),
                    },
                    JoinOutcome::Preempted | JoinOutcome::Busy,
                    true,
                ) = (*step, outcome, m == *state)
                {
                    let mut later = m.clone();
                    for other in 0..2 {
                        let _ = later.step(JoinStep::Serve { core: other });
                    }
                    let _ = later.step(JoinStep::IommuServe);
                    for other in 0..2 {
                        let _ = later.step(JoinStep::Resume { core: other });
                    }
                    let settled = later.clone();
                    let again = later.step(JoinStep::Call { core, call });
                    let held_back = matches!(again, Ok(JoinOutcome::Preempted | JoinOutcome::Busy));
                    if held_back && later == settled {
                        seen.stuck += 1;
                    }
                }
                for (call, by) in watched.iter().zip(&before) {
                    // `Seal`, `Map` and `MapTable` may be told "busy"
                    // again for a new reason; what takes memory back
                    // may not.
                    let must_end = matches!(
                        call,
                        Call::Delete { .. } | Call::Revoke { .. } | Call::Unmap { .. }
                    );
                    if !must_end || by.iter().all(Option::is_none) {
                        continue;
                    }
                    let now = m.held_back_by(*call);
                    if now.iter().flatten().any(|r| !by.contains(&Some(*r))) {
                        seen.new_blocker += 1;
                    }
                }
                if let Err(b) = m.check() {
                    seen.broken.get_or_insert(b);
                    continue;
                }
                if visited.insert(print(&m)) && level + 1 < depth {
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
    assert_eq!(seen.stuck, 0);
    assert_eq!(seen.put_off, 0);
    assert_eq!(seen.zero_idle, 0);
    assert_eq!((seen.revoke_grew, seen.revoke_idle), (0, 0));
    assert!(seen.mid_revoke > 1000, "{}", seen.mid_revoke);
    // The interesting cases were reached.
    assert!(seen.waiting > 0 && seen.busy > 0 && seen.preempted > 0);
    assert!(seen.sealed > 0 && seen.freed > 0 && seen.remade > 0);
    assert!(seen.tables_out > 0 && seen.table_busy > 0 && seen.cached > 0);
}

/// Core 1 writes the frame through its TLB, and one call zeroes a
/// quarter of a page.
fn loaded_in_small_steps(rules: JoinRules) -> J<2> {
    let mut m = J::<2>::new(world().with_zero_step(1024).unwrap(), rules);
    let touch = JoinStep::Touch {
        core: 1,
        slot: root(SHARED),
    };
    assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
    m.check().unwrap();
    m
}

#[test]
fn every_short_interleaving_with_zeroing_in_small_steps_keeps_every_invariant() {
    let seen = explore(
        JoinRules::SPEC,
        depth(),
        loaded_in_small_steps(JoinRules::SPEC),
    );
    assert_eq!(seen.broken, None);
    assert_eq!((seen.no_progress, seen.stuck, seen.put_off), (0, 0, 0));
    assert_eq!((seen.revoke_grew, seen.revoke_idle), (0, 0));
    // Calls that zeroed a step and made nothing were reached, each left
    // more zeroed than it found, and objects were still made in the end.
    assert!(seen.zeroing > 100, "{}", seen.zeroing);
    assert_eq!(seen.zero_idle, 0);
    assert!(seen.remade > 0 && seen.freed > 0);
}

/// The first world with a second level: a table in the top table of the
/// first address space, and the shared frame mapped through it.
fn levels_world() -> S {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::PageTable, 0, &[root(LOWER)]).unwrap();
    s.map_lower_table(root(LOWER), root(SPACE)).unwrap();
    let lower = s.cap(root(LOWER)).unwrap().unwrap().obj;
    s.unmap(root(SHARED)).unwrap();
    s.map_at(root(SHARED), root(SPACE), Some(lower), Access::Write, None)
        .unwrap();
    s.check().unwrap();
    s
}

fn levels_loaded<const K: usize>(rules: JoinRules) -> J<K> {
    let mut m = J::<K>::new(levels_world(), rules);
    let touch = JoinStep::Touch {
        core: 1,
        slot: root(SHARED),
    };
    assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
    m.check().unwrap();
    m
}

/// Kernel spec §5.5 rule 8 with two levels (review finding C37-3). A core
/// remembers a pointer to the lower table and does not come through the
/// top table again. When the top table is deleted the lower one is not
/// visited; it is cut loose. Until every core has answered that removal,
/// the lower table goes in nowhere, and if its last capability goes too
/// its memory stays, held by that same record. An empty table goes with
/// the call done at once (counted in the enumeration below); one with a
/// mapping inside makes its caller wait like any other removal.
#[test]
fn a_lower_table_cut_loose_waits_for_the_removal_above_it() {
    let through_the_pointer = JoinStep::CachedTouch {
        core: Some(1),
        slot: root(SHARED),
    };
    let elsewhere = Call::MapLowerTable {
        table: root(LOWER),
        space: root(OTHER_SPACE),
    };
    let mut m = levels_loaded::<3>(JoinRules::SPEC);
    let f = frame(m.caps());
    let lower = m.caps().cap(root(LOWER)).unwrap().unwrap().obj;
    assert_eq!(m.step(through_the_pointer), Ok(JoinOutcome::Loaded));

    assert_eq!(call(&mut m, 0, delete(TABLE)), JoinOutcome::Waiting);
    m.check().unwrap();
    // No walk from the root reaches the frame; core 1 still does.
    assert_eq!(
        m.step(JoinStep::Touch {
            core: 2,
            slot: root(SHARED)
        }),
        Ok(JoinOutcome::Fault)
    );
    assert_eq!(m.step(through_the_pointer), Ok(JoinOutcome::Loaded));
    assert!(m.holds(1, f, Access::Write));
    assert_eq!(
        call(&mut m, 2, SEAL),
        JoinOutcome::Refused(Error::MappingConflict)
    );
    // The lower table is installed nowhere and goes in nowhere yet.
    assert_eq!(m.caps().table_parent(lower), None);
    assert_eq!(call(&mut m, 2, elsewhere), JoinOutcome::Busy);
    assert_eq!(m.held_back_by(elsewhere).iter().flatten().count(), 1);
    assert_eq!(
        call(&mut m, 2, Call::UnmapTable { table: root(LOWER) }),
        JoinOutcome::Refused(Error::NotMapped)
    );
    // Its capability goes at once, and with it the mapping inside: a
    // removal like any other, so the caller waits with its work done.
    // The table stays while core 1 may read it.
    let mut gone = m.clone();
    assert_eq!(call(&mut gone, 2, delete(LOWER)), JoinOutcome::Waiting);
    assert_eq!(gone.caps().caps_to(lower), 0);
    assert_eq!(gone.caps().object_kind(lower), Some(Kind::PageTable));
    gone.check().unwrap();
    assert_eq!(gone.step(through_the_pointer), Ok(JoinOutcome::Loaded));
    gone.check().unwrap();
    for core in [0, 1, 2] {
        gone.step(JoinStep::Serve { core }).unwrap();
    }
    assert_eq!(gone.step(through_the_pointer), Ok(JoinOutcome::Fault));
    for core in [0, 2] {
        assert_eq!(gone.step(JoinStep::Resume { core }), Ok(JoinOutcome::Done));
    }
    assert_eq!(gone.caps().object_kind(lower), None);
    gone.check().unwrap();

    // Emptied first, its capability goes at once, and the table still
    // stays for as long as a core may remember it.
    let mut empty = levels_loaded::<3>(JoinRules::SPEC);
    let unmap = Call::Unmap {
        frame: root(SHARED),
    };
    assert_eq!(empty.step(through_the_pointer), Ok(JoinOutcome::Loaded));
    assert_eq!(call(&mut empty, 0, unmap), JoinOutcome::Waiting);
    for core in [1, 2] {
        empty.step(JoinStep::Serve { core }).unwrap();
    }
    assert_eq!(
        empty.step(JoinStep::Resume { core: 0 }),
        Ok(JoinOutcome::Done)
    );
    assert_eq!(call(&mut empty, 0, delete(TABLE)), JoinOutcome::Waiting);
    // The call that removes it names it in its own record and waits.
    assert_eq!(call(&mut empty, 2, delete(LOWER)), JoinOutcome::Waiting);
    assert_eq!(empty.caps().object_kind(lower), Some(Kind::PageTable));
    empty.check().unwrap();
    for core in [0, 1, 2] {
        empty.step(JoinStep::Serve { core }).unwrap();
    }
    assert_eq!(empty.caps().object_kind(lower), Some(Kind::PageTable));
    assert_eq!(
        empty.step(JoinStep::Resume { core: 0 }),
        Ok(JoinOutcome::Done)
    );
    // The second record is not retired yet.
    assert_eq!(empty.caps().object_kind(lower), Some(Kind::PageTable));
    empty.check().unwrap();
    assert_eq!(
        empty.step(JoinStep::Resume { core: 2 }),
        Ok(JoinOutcome::Done)
    );
    assert_eq!(empty.caps().object_kind(lower), None);
    empty.check().unwrap();

    // Once every core has answered, the table is emptied and goes in.
    for core in [1, 2] {
        m.step(JoinStep::Serve { core }).unwrap();
    }
    assert!(!m.holds(1, f, Access::Write));
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(
        call(&mut m, 2, elsewhere),
        JoinOutcome::Refused(Error::NotEmpty)
    );
    assert_eq!(
        call(
            &mut m,
            2,
            Call::Unmap {
                frame: root(SHARED)
            }
        ),
        JoinOutcome::Done
    );
    assert_eq!(call(&mut m, 2, elsewhere), JoinOutcome::Done);
    m.check().unwrap();

    // Without the hold the lower table's memory is free under core 1.
    let mut m = levels_loaded::<3>(JoinRules {
        hold_tables: false,
        ..JoinRules::SPEC
    });
    assert_eq!(call(&mut m, 0, delete(TABLE)), JoinOutcome::Waiting);
    let _ = m.step(JoinStep::Call {
        core: 2,
        call: delete(LOWER),
    });
    assert_eq!(m.check(), Err(JoinBroken::FreedTable));
}

/// The same enumeration from the world with two levels of tables.
#[test]
fn every_short_interleaving_with_two_levels_of_tables_keeps_every_invariant() {
    let seen = explore(JoinRules::SPEC, depth() - 1, levels_loaded(JoinRules::SPEC));
    assert_eq!(seen.broken, None);
    assert_eq!((seen.no_progress, seen.stuck, seen.put_off), (0, 0, 0));
    assert_eq!((seen.revoke_grew, seen.revoke_idle), (0, 0));
    assert!(seen.lower_kept > 0 && seen.lower_busy > 0, "{seen:?}");
    assert!(seen.cached > 0 && seen.tables_out > 0);
}

/// Review finding C-K5-4. A table cut loose is named by a later record
/// than the table above it, and a walk cache may lead from the upper
/// table into the lower one. So whoever has answered for the lower table
/// must have answered for the upper: a party answers all its records in
/// one step, and a core answers the others' before it retires its own.
/// With the rule off (the newest record only) the invariant says so.
#[test]
fn nobody_answers_for_a_lower_table_before_the_one_above_it() {
    let scene = |rules| {
        let mut m = levels_loaded::<3>(rules);
        assert_eq!(call(&mut m, 0, delete(TABLE)), JoinOutcome::Waiting);
        assert_eq!(call(&mut m, 2, delete(LOWER)), JoinOutcome::Waiting);
        m.check().unwrap();
        m
    };
    let mut m = scene(JoinRules::SPEC);
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    m.check().unwrap();
    // Core 2 has all its answers once core 0 has served, and still owes
    // its own answer to core 0's record.
    m.step(JoinStep::Serve { core: 0 }).unwrap();
    assert_eq!(
        m.step(JoinStep::Resume { core: 2 }),
        Err(JoinError::NotEnabled)
    );
    m.step(JoinStep::Serve { core: 2 }).unwrap();
    for core in [0, 2] {
        assert_eq!(m.step(JoinStep::Resume { core }), Ok(JoinOutcome::Done));
    }
    m.check().unwrap();

    let rules = JoinRules {
        answer_in_order: false,
        ..JoinRules::SPEC
    };
    let mut m = scene(rules);
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.check(), Err(JoinBroken::AnswerOrder));
}

/// Device memory among cores (review finding C30-3): a driver's mapping
/// of its registers is uncached in the table and in every core that
/// loads it, ordinary memory is cached, and the registers are let go of
/// like any other frame, only when every core has answered.
#[test]
fn device_registers_are_reached_uncached_and_let_go_like_any_frame() {
    let mut s = S::boot_with_device(16, 14).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Frame, 0, &[root(OWNER)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    table(&mut s, TABLE, SPACE);
    s.retype(
        S::device_untyped_slot(),
        Kind::Frame,
        0,
        &[root(DEVICE_FRAME)],
    )
    .unwrap();
    s.map(root(DEVICE_FRAME), root(SPACE), Access::Write, None)
        .unwrap();
    s.map(root(OWNER), root(SPACE), Access::Write, None)
        .unwrap();
    assert!(s.mapping(root(DEVICE_FRAME)).unwrap().unwrap().uncached);
    assert!(!s.mapping(root(OWNER)).unwrap().unwrap().uncached);
    let registers = s.cap(root(DEVICE_FRAME)).unwrap().unwrap().obj;
    let mut m = J::<2>::new(s, JoinRules::SPEC);
    for slot in [DEVICE_FRAME, OWNER] {
        let touch = JoinStep::Touch {
            core: 1,
            slot: root(slot),
        };
        assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
    }
    m.check().unwrap();
    assert!(m.holds(1, registers, Access::Write));
    assert!(m.holds_uncached(1, registers));
    assert!(!m.holds_uncached(1, frame(m.caps())));
    // Taking the device back: the frame object stays while core 1 can
    // still reach the registers.
    assert_eq!(call(&mut m, 0, delete(DEVICE_FRAME)), JoinOutcome::Waiting);
    assert_eq!(m.caps().object_kind(registers), Some(Kind::Frame));
    m.check().unwrap();
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.caps().object_kind(registers), None);
    m.check().unwrap();
}

/// The first world with three levels: a table in the top table of the
/// first address space, a table in that one, and the shared frame mapped
/// through the last.
fn deep_world() -> S {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::PageTable, 0, &[root(LOWER), root(BOTTOM)])
        .unwrap();
    s.map_lower_table(root(LOWER), root(SPACE)).unwrap();
    let lower = s.cap(root(LOWER)).unwrap().unwrap().obj;
    let bottom = s.cap(root(BOTTOM)).unwrap().unwrap().obj;
    s.map_table_under(root(BOTTOM), root(SPACE), lower).unwrap();
    s.unmap(root(SHARED)).unwrap();
    s.map_at(root(SHARED), root(SPACE), Some(bottom), Access::Write, None)
        .unwrap();
    s.check().unwrap();
    s
}

fn deep_loaded<const K: usize>(rules: JoinRules) -> J<K> {
    let mut m = J::<K>::new(deep_world(), rules);
    let touch = JoinStep::Touch {
        core: 1,
        slot: root(SHARED),
    };
    assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
    m.check().unwrap();
    m
}

/// Kernel spec §5.5 rule 8 with three levels (review finding C38-2). A
/// core remembers a pointer to the bottom table. The removal of the top
/// table, two levels up, is the record that tells of it: the walk from a
/// table goes all the way to the space, and a table cut loose is held
/// while a record names any table above it, not only the nearest: the
/// call that removes it names it in its own record.
#[test]
fn a_table_two_levels_below_a_removal_waits_for_it() {
    let through_the_pointer = JoinStep::CachedTouch {
        core: Some(1),
        slot: root(SHARED),
    };
    let mut m = deep_loaded::<4>(JoinRules::SPEC);
    let f = frame(m.caps());
    let lower = m.caps().cap(root(LOWER)).unwrap().unwrap().obj;
    let bottom = m.caps().cap(root(BOTTOM)).unwrap().unwrap().obj;
    assert_eq!(m.step(through_the_pointer), Ok(JoinOutcome::Loaded));

    assert_eq!(call(&mut m, 0, delete(TABLE)), JoinOutcome::Waiting);
    m.check().unwrap();
    // No walk from the root reaches the frame; core 1 still does, and
    // nobody seals the frame meanwhile.
    assert_eq!(
        m.step(JoinStep::Touch {
            core: 2,
            slot: root(SHARED)
        }),
        Ok(JoinOutcome::Fault)
    );
    assert_eq!(m.step(through_the_pointer), Ok(JoinOutcome::Loaded));
    assert!(m.holds(1, f, Access::Write));
    assert_eq!(
        call(&mut m, 2, SEAL),
        JoinOutcome::Refused(Error::MappingConflict)
    );
    // The bottom table is still in the middle one, which leads nowhere.
    assert_eq!(m.caps().table_parent(bottom), Some(lower));
    assert_eq!(m.caps().table_parent(lower), None);
    // Nothing goes in below the cut.
    assert_eq!(
        call(
            &mut m,
            2,
            Call::MapUnder {
                frame: root(OWNER),
                space: root(SPACE),
                under: root(BOTTOM)
            }
        ),
        JoinOutcome::Refused(Error::NotConfigured)
    );

    // The bottom table's capability goes at once with the mapping
    // inside, the caller waits with its work done, and the table stays
    // while core 1 may read it: held by the record of the top table.
    let mut gone = m.clone();
    assert_eq!(call(&mut gone, 2, delete(BOTTOM)), JoinOutcome::Waiting);
    assert_eq!(gone.caps().caps_to(bottom), 0);
    assert_eq!(gone.caps().object_kind(bottom), Some(Kind::PageTable));
    gone.check().unwrap();
    assert_eq!(gone.step(through_the_pointer), Ok(JoinOutcome::Loaded));
    gone.check().unwrap();
    for core in [0, 1, 2, 3] {
        gone.step(JoinStep::Serve { core }).unwrap();
    }
    assert_eq!(gone.step(through_the_pointer), Ok(JoinOutcome::Fault));
    for core in [0, 2] {
        assert_eq!(gone.step(JoinStep::Resume { core }), Ok(JoinOutcome::Done));
    }
    assert_eq!(gone.caps().object_kind(bottom), None);
    gone.check().unwrap();

    // The middle table goes the same way, named by the call that
    // removes it, and takes nothing with it: the bottom one is then two
    // removals below, and still held.
    let mut middle = m.clone();
    assert_eq!(call(&mut middle, 2, delete(LOWER)), JoinOutcome::Waiting);
    assert_eq!(middle.caps().object_kind(lower), Some(Kind::PageTable));
    middle.check().unwrap();
    // The bottom table is now in a table that is only kept, so it is
    // nowhere; it still goes in nowhere else while core 1 may remember
    // it.
    let elsewhere = Call::MapLowerTable {
        table: root(BOTTOM),
        space: root(OTHER_SPACE),
    };
    assert_eq!(call(&mut middle, 3, elsewhere), JoinOutcome::Busy);
    // By the record that names the middle table, the nearest above it.
    assert_eq!(middle.held_back_by(elsewhere).iter().flatten().count(), 1);
    assert_eq!(call(&mut middle, 3, delete(BOTTOM)), JoinOutcome::Waiting);
    assert_eq!(middle.caps().object_kind(bottom), Some(Kind::PageTable));
    middle.check().unwrap();
    assert_eq!(middle.step(through_the_pointer), Ok(JoinOutcome::Loaded));
    for core in [0, 1, 2, 3] {
        middle.step(JoinStep::Serve { core }).unwrap();
    }
    for core in [0, 2, 3] {
        assert_eq!(
            middle.step(JoinStep::Resume { core }),
            Ok(JoinOutcome::Done)
        );
    }
    assert_eq!(middle.caps().object_kind(lower), None);
    assert_eq!(middle.caps().object_kind(bottom), None);
    middle.check().unwrap();

    // The cut in the middle instead, with the top table in its place:
    // the middle table's memory is kept while a core may remember it,
    // and a table that is only kept is no way down. No walk from the
    // root reaches the frame, and nothing goes in beneath.
    let mut cut = deep_loaded::<3>(JoinRules::SPEC);
    assert_eq!(cut.step(through_the_pointer), Ok(JoinOutcome::Loaded));
    assert_eq!(call(&mut cut, 0, delete(LOWER)), JoinOutcome::Waiting);
    assert_eq!(cut.caps().object_kind(lower), Some(Kind::PageTable));
    cut.check().unwrap();
    let from_the_root = JoinStep::Touch {
        core: 2,
        slot: root(SHARED),
    };
    assert_eq!(cut.step(from_the_root), Ok(JoinOutcome::Fault));
    assert_eq!(
        cut.caps().clone().store(root(SHARED)),
        Err(Error::NotMapped)
    );
    assert_eq!(
        call(
            &mut cut,
            2,
            Call::MapUnder {
                frame: root(OWNER),
                space: root(SPACE),
                under: root(BOTTOM)
            }
        ),
        JoinOutcome::Refused(Error::NotConfigured)
    );
    assert_eq!(cut.step(through_the_pointer), Ok(JoinOutcome::Loaded));
    assert_eq!(
        call(&mut cut, 2, SEAL),
        JoinOutcome::Refused(Error::MappingConflict)
    );
    for core in [1, 2] {
        cut.step(JoinStep::Serve { core }).unwrap();
    }
    assert_eq!(
        cut.step(JoinStep::Resume { core: 0 }),
        Ok(JoinOutcome::Done)
    );
    assert_eq!(cut.caps().object_kind(lower), None);
    assert_eq!(cut.step(through_the_pointer), Ok(JoinOutcome::Fault));
    cut.check().unwrap();

    // Once every core has answered, the frame can be sealed.
    for core in [1, 2, 3] {
        m.step(JoinStep::Serve { core }).unwrap();
    }
    assert!(!m.holds(1, f, Access::Write));
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.step(through_the_pointer), Ok(JoinOutcome::Fault));
    assert_eq!(
        call(
            &mut m,
            2,
            Call::Unmap {
                frame: root(SHARED)
            }
        ),
        JoinOutcome::Done
    );
    assert_eq!(call(&mut m, 2, SEAL), JoinOutcome::Done);
    m.check().unwrap();
}

/// The same enumeration from the world with three levels of tables.
#[test]
fn every_short_interleaving_with_three_levels_of_tables_keeps_every_invariant() {
    let seen = explore(JoinRules::SPEC, depth() - 1, deep_loaded(JoinRules::SPEC));
    assert_eq!(seen.broken, None);
    assert_eq!((seen.no_progress, seen.stuck, seen.put_off), (0, 0, 0));
    assert_eq!((seen.revoke_grew, seen.revoke_idle), (0, 0));
    assert!(seen.lower_kept > 0, "{seen:?}");
    assert!(seen.cached > 0 && seen.tables_out > 0);
}

/// A CNode made from the boot untyped memory; its only capability is in
/// the root CNode. It holds capabilities to objects that were not made
/// from that memory, and the only capability to a second such CNode.
const BOX: u16 = DEVICE_FRAME;

/// A revoke of the boot untyped memory, part done: stopped one round
/// before the destruction of the CNode begins, and stopped where it has
/// begun and not ended.
fn zombie_worlds() -> [S; 2] {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::CNode, 0, &[root(BOX)]).unwrap();
    let cnode = s.cap(root(BOX)).unwrap().unwrap().obj;
    let inside = |index| SlotRef { cnode, index };
    // The revoke does not find these below the untyped capability, only
    // inside the CNodes it has to destroy.
    s.copy(S::exec_grant_slot(), inside(0), Rights::ALL)
        .unwrap();
    s.copy(S::iommu_control_slot(), inside(1), Rights::ALL)
        .unwrap();
    s.retype(u, Kind::CNode, 0, &[inside(2)]).unwrap();
    let inner = s.cap(inside(2)).unwrap().unwrap().obj;
    s.copy(
        S::exec_grant_slot(),
        SlotRef {
            cnode: inner,
            index: 5,
        },
        Rights::ALL,
    )
    .unwrap();
    // A second capability to the first CNode: it is destroyed when the
    // later of the two goes.
    s.copy(root(BOX), root(TICKET), Rights::ALL).unwrap();
    // Made last, so removed first: the revoke is under way a round
    // before it comes to the CNodes.
    s.retype(u, Kind::Endpoint, 0, &[root(DEVICE_TABLE)])
        .unwrap();
    s.check().unwrap();
    // A revoke with all the budget it wants ends.
    let mut whole = s.clone();
    assert_eq!(whole.revoke(u, 10_000), Ok(Progress::Done));
    whole.check().unwrap();
    assert_eq!(whole.cap(root(BOX)), Ok(None));

    assert_eq!(s.revoke(u, 1), Ok(Progress::Preempted));
    let mut before = s.clone();
    for _ in 0..64 {
        if every_slot().any(|r| s.is_zombie(r) == Ok(true)) {
            break;
        }
        before = s.clone();
        assert_eq!(s.revoke(u, 1), Ok(Progress::Preempted));
        s.check().unwrap();
    }
    assert!(every_slot().any(|r| s.is_zombie(r) == Ok(true)));
    assert!(!every_slot().any(|r| before.is_zombie(r) == Ok(true)));
    assert_eq!(s.is_revoking(u), Ok(true));
    assert_eq!(before.is_revoking(u), Ok(true));
    assert!(s.holds(inside(0)) && s.holds(inside(1)));
    [before, s]
}

/// A revoke that has to destroy CNodes, one inside the other, does so a
/// step a round among the other core's calls, and the beginning of a
/// destruction adds nothing to what it has left to do (review findings
/// C34-1, C35-1).
#[test]
fn a_revoke_that_meets_a_cnode_being_destroyed_finishes_it() {
    for world in zombie_worlds() {
        let start = J::<2>::new(world, JoinRules::SPEC);
        start.check().unwrap();
        let seen = explore(JoinRules::SPEC, 4, start);
        assert_eq!(seen.broken, None);
        assert_eq!((seen.no_progress, seen.stuck, seen.put_off), (0, 0, 0));
        assert_eq!((seen.revoke_grew, seen.revoke_idle), (0, 0));
        assert!(seen.met_zombie > 10, "{}", seen.met_zombie);
    }
}

/// What the model says holds a call back (`held_back_by`) is what does,
/// in every state; and a call that takes something away is held back by
/// nothing (review finding C25-1).
#[test]
fn only_seal_map_and_map_table_are_held_back_and_each_time_by_a_record() {
    let depth = depth() - 1;
    for start in [loaded(JoinRules::SPEC), exec_loaded(JoinRules::SPEC)] {
        let seen = explore_with(JoinRules::SPEC, depth, start, true);
        assert_eq!(seen.broken, None);
        assert_eq!(seen.new_blocker, 0);
        assert!(seen.held_back > 100, "{seen:?}");
    }
}

/// From the second world: a sealed frame that a core runs, and a frame
/// that a device writes.
#[test]
fn every_short_interleaving_with_code_and_a_device_keeps_every_invariant() {
    let seen = explore(JoinRules::SPEC, depth(), exec_loaded(JoinRules::SPEC));
    assert_eq!(seen.broken, None);
    assert_eq!(seen.no_progress, 0);
    assert_eq!(seen.stuck, 0);
    assert_eq!(seen.put_off, 0);
    assert!(seen.waiting > 0 && seen.busy > 0 && seen.preempted > 0);
    assert!(seen.freed > 0);
    assert!(seen.tables_out > 0 && seen.table_busy > 0 && seen.cached > 0);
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
        JoinRules {
            table_shoot_down: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            hold_tables: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            hold_spaces: false,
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
        let step = oldest_first(&m, all[(rng.next() % all.len() as u64) as usize]);
        let before = m.clone();
        match m.step(step) {
            Err(JoinError::NotEnabled) => assert!(m == before),
            Err(e) => panic!("{e:?} at {step:?} in {before:?}"),
            Ok(outcome) => {
                let takes_away = matches!(
                    step,
                    JoinStep::Call {
                        call: Call::Delete { .. } | Call::Revoke { .. } | Call::Unmap { .. },
                        ..
                    }
                );
                let put_off = matches!(outcome, JoinOutcome::Busy | JoinOutcome::Preempted);
                assert!(
                    !(takes_away && put_off && m == before),
                    "{step:?} was put off in {before:?}"
                );
                note(&mut seen, step, outcome, &m, start_frame);
                if let Err(b) = m.check() {
                    panic!("{b:?} after {step:?} in {before:?}");
                }
            }
        }
    }
    eprintln!("random, {total} steps: {seen:?}");
    assert!(seen.waiting > 0 && seen.busy > 0 && seen.preempted > 0);
    assert!(seen.sealed > 0 && seen.freed > 0);
    assert!(seen.tables_out > 0 && seen.table_busy > 0 && seen.cached > 0);
}
