//! Devices attached to DMA domains, with cores and the IOMMU each
//! remembering what they last read (hardware layer design §5e, H5-7):
//! every short interleaving of attach, detach, unmap, the capabilities
//! going, memory coming back as new objects, and a device asking.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use columen_model::KernelCall as Call;
use columen_model::{
    Access, JoinBroken, JoinError, JoinOutcome, JoinRules, JoinStep, Joined, Kind, ObjId, Rights,
    SlotRef, State,
};

type S = State<14, 16>;
type J = Joined<14, 16, 2>;

const fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: ObjId(0),
        index,
    }
}

const FRAME: u16 = 2;
const DOMAIN: u16 = 3;
const OTHER: u16 = 4;
const TABLE: u16 = 5;
const SPARE: u16 = 6;
/// The two devices, where the kernel puts them at boot.
const FIRST: u16 = 13;
const SECOND: u16 = 12;
const BIG: u32 = u32::MAX;

/// A frame a device writes through the first domain, to which the
/// first device is attached; a second domain and a second device,
/// attached to nothing.
fn world() -> S {
    let mut s = S::boot_full(16).unwrap().with_groups(2).unwrap();
    assert_eq!(s.group_slot(0), Some(root(FIRST)));
    assert_eq!(s.group_slot(1), Some(root(SECOND)));
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Frame, 0, &[root(FRAME)]).unwrap();
    for domain in [DOMAIN, OTHER] {
        s.make_dma_domain(u, S::iommu_control_slot(), root(domain))
            .unwrap();
    }
    s.retype(u, Kind::PageTable, 0, &[root(TABLE)]).unwrap();
    s.map_table(root(TABLE), root(DOMAIN)).unwrap();
    s.map(root(FRAME), root(DOMAIN), Access::Write, None)
        .unwrap();
    s.attach(root(DOMAIN), root(FIRST)).unwrap();
    s.check().unwrap();
    s
}

fn id(m: &J, slot: u16) -> ObjId {
    m.caps().cap(root(slot)).unwrap().unwrap().obj
}

fn call(m: &mut J, core: usize, call: Call) -> JoinOutcome {
    m.step(JoinStep::Call { core, call }).unwrap()
}

const TOUCH: JoinStep = JoinStep::DeviceTouch { slot: root(FRAME) };
const CACHED: JoinStep = JoinStep::CachedTouch {
    core: None,
    slot: root(FRAME),
};

fn detach(domain: u16, device: u16) -> Call {
    Call::Detach {
        domain: root(domain),
        device: root(device),
    }
}
fn attach(domain: u16, device: u16) -> Call {
    Call::Attach {
        domain: root(domain),
        device: root(device),
    }
}
fn delete(slot: u16) -> Call {
    Call::Delete {
        slot: root(slot),
        budget: BIG,
    }
}

/// A device gets through only to the domain it is attached to, and
/// the IOMMU remembers which that was.
#[test]
fn a_device_reaches_only_the_domain_it_is_attached_to() {
    let mut m = J::new(world(), JoinRules::SPEC);
    let (frame, domain, first) = (id(&m, FRAME), id(&m, DOMAIN), id(&m, FIRST));
    assert_eq!(m.device_remembers(first), None);
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Loaded));
    assert!(m.device_holds(frame, Access::Write));
    assert_eq!(m.device_remembers(first), Some(domain));
    assert_eq!(m.device_remembers(id(&m, SECOND)), None);
    m.check().unwrap();

    // With no device attached nothing gets through, and the IOMMU
    // holds nothing.
    let mut s = world();
    s.detach_from(root(DOMAIN), root(FIRST)).unwrap();
    let mut m = J::new(s, JoinRules::SPEC);
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Fault));
    assert_eq!(m.step(CACHED), Ok(JoinOutcome::Fault));
    assert!(!m.device_holds(frame, Access::Read));
    m.check().unwrap();
    // Attaching waits for the IOMMU, which may remember the device as
    // blocked, and then the device gets through.
    assert_eq!(
        call(&mut m, 0, attach(DOMAIN, SECOND)),
        JoinOutcome::Waiting
    );
    assert_eq!(
        m.step(JoinStep::Serve { core: 1 }),
        Ok(JoinOutcome::Stepped)
    );
    assert_eq!(m.step(JoinStep::IommuServe), Ok(JoinOutcome::Stepped));
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Loaded));
    assert_eq!(m.device_remembers(id(&m, SECOND)), Some(domain));
    assert_eq!(m.device_remembers(first), None);
    m.check().unwrap();
}

/// `Detach` returns when the IOMMU has forgotten the device's domain;
/// until then the device may still get through, and with the domain's
/// last device everything the IOMMU held of the domain goes.
#[test]
fn detach_waits_until_the_iommu_has_forgotten_the_device() {
    let mut m = J::new(world(), JoinRules::SPEC);
    let (frame, domain, first) = (id(&m, FRAME), id(&m, DOMAIN), id(&m, FIRST));
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Loaded));
    assert_eq!(call(&mut m, 0, detach(DOMAIN, FIRST)), JoinOutcome::Waiting);
    assert_eq!(m.caps().attached_to(first), None);
    // The capability state says detached; the hardware has not heard.
    assert_eq!(m.device_remembers(first), Some(domain));
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Loaded));
    assert!(m.device_holds(frame, Access::Write));
    m.check().unwrap();
    // The other core's answer is not the IOMMU's.
    assert_eq!(
        m.step(JoinStep::Serve { core: 1 }),
        Ok(JoinOutcome::Stepped)
    );
    assert_eq!(
        m.step(JoinStep::Resume { core: 0 }),
        Err(JoinError::NotEnabled)
    );
    assert_eq!(m.step(JoinStep::IommuServe), Ok(JoinOutcome::Stepped));
    assert_eq!(m.device_remembers(first), None);
    assert!(!m.device_holds(frame, Access::Read));
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Fault));
    assert_eq!(m.step(CACHED), Ok(JoinOutcome::Fault));
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    m.check().unwrap();
    // The frame's mapping is still there, for whichever device comes
    // next; its removal now is answered with nothing left to forget.
    assert_eq!(
        call(&mut m, 0, attach(DOMAIN, SECOND)),
        JoinOutcome::Waiting
    );
    assert_eq!(
        m.step(JoinStep::Serve { core: 1 }),
        Ok(JoinOutcome::Stepped)
    );
    assert_eq!(m.step(JoinStep::IommuServe), Ok(JoinOutcome::Stepped));
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Loaded));
    m.check().unwrap();
}

/// With another device still attached, a detach takes only the one
/// device's way: what the IOMMU holds of the domain stays for the
/// other.
#[test]
fn a_detach_that_leaves_a_device_leaves_the_domains_translations() {
    let mut s = world();
    s.attach(root(DOMAIN), root(SECOND)).unwrap();
    let mut m = J::new(s, JoinRules::SPEC);
    let (frame, domain) = (id(&m, FRAME), id(&m, DOMAIN));
    let (first, second) = (id(&m, FIRST), id(&m, SECOND));
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Loaded));
    assert_eq!(m.device_remembers(second), Some(domain));
    assert_eq!(call(&mut m, 0, detach(DOMAIN, FIRST)), JoinOutcome::Waiting);
    assert_eq!(m.step(JoinStep::IommuServe), Ok(JoinOutcome::Stepped));
    assert_eq!(
        m.step(JoinStep::Serve { core: 1 }),
        Ok(JoinOutcome::Stepped)
    );
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.device_remembers(first), None);
    assert_eq!(m.device_remembers(second), Some(domain));
    assert!(m.device_holds(frame, Access::Write));
    m.check().unwrap();
}

/// The device's last capability goes, or the domain's: the same wait,
/// and the domain's memory is not handed out again before it is over.
#[test]
fn a_device_or_a_domain_that_goes_is_waited_for_like_a_detach() {
    let mut m = J::new(world(), JoinRules::SPEC);
    let (domain, first) = (id(&m, DOMAIN), id(&m, FIRST));
    // The device object goes at once; what the IOMMU remembers is
    // of its group.
    let group = m.caps().group_of(first).unwrap();
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Loaded));
    assert_eq!(call(&mut m, 0, delete(FIRST)), JoinOutcome::Waiting);
    assert_eq!(m.group_remembers(group), Some(domain));
    assert_eq!(m.caps().devices_of(domain), Some(0));
    m.check().unwrap();
    assert_eq!(m.step(JoinStep::IommuServe), Ok(JoinOutcome::Stepped));
    assert_eq!(m.group_remembers(group), None);
    m.check().unwrap();

    let mut m = J::new(world(), JoinRules::SPEC);
    assert_eq!(m.step(TOUCH), Ok(JoinOutcome::Loaded));
    assert_eq!(call(&mut m, 0, delete(DOMAIN)), JoinOutcome::Waiting);
    assert_eq!(m.caps().attached_to(first), None);
    assert_eq!(m.device_remembers(first), Some(domain));
    // The domain object stays until the IOMMU has answered.
    assert_eq!(m.caps().object_kind(domain), Some(Kind::DmaDomain));
    m.check().unwrap();
    assert_eq!(m.step(JoinStep::IommuServe), Ok(JoinOutcome::Stepped));
    assert_eq!(
        m.step(JoinStep::Serve { core: 1 }),
        Ok(JoinOutcome::Stepped)
    );
    assert_eq!(m.device_remembers(first), None);
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    assert_eq!(m.caps().object_kind(domain), None);
    m.check().unwrap();
}

fn steps() -> Vec<JoinStep> {
    let mut calls = vec![
        detach(DOMAIN, FIRST),
        attach(DOMAIN, FIRST),
        attach(OTHER, FIRST),
        detach(OTHER, FIRST),
        attach(DOMAIN, SECOND),
        detach(DOMAIN, SECOND),
        delete(FRAME),
        delete(FIRST),
        delete(DOMAIN),
        delete(TABLE),
        Call::Unmap { frame: root(FRAME) },
        Call::Map {
            frame: root(FRAME),
            space: root(DOMAIN),
            access: Access::Write,
            grant: None,
        },
        Call::UnmapTable { table: root(TABLE) },
        Call::MapTable {
            table: root(TABLE),
            space: root(OTHER),
        },
        Call::Seal { frame: root(FRAME) },
        Call::Copy {
            src: root(FIRST),
            dst: root(SPARE),
            mask: Rights::ALL,
        },
    ];
    // Memory comes back as new objects.
    for kind in [Kind::Frame, Kind::PageTable] {
        calls.push(Call::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            size_bits: 0,
            dst: root(SPARE),
        });
    }
    let mut out = Vec::new();
    for core in 0..2 {
        for call in &calls {
            out.push(JoinStep::Call { core, call: *call });
        }
        out.push(JoinStep::Serve { core });
        out.push(JoinStep::Resume { core });
    }
    out.push(TOUCH);
    out.push(CACHED);
    out.push(JoinStep::IommuServe);
    out
}

#[derive(Default, Debug)]
struct Seen {
    states: usize,
    broken: Option<(JoinBroken, Vec<JoinStep>)>,
    /// Calls that had to wait, and of those the ones that named a
    /// device.
    waiting: usize,
    /// A device got through while the capability state said it was
    /// attached to nothing.
    late: usize,
    /// A device was refused.
    faults: usize,
    /// Memory was made into a new object.
    remade: usize,
}

fn print(m: &J) -> (u64, u64) {
    let mut a = std::collections::hash_map::DefaultHasher::new();
    m.hash(&mut a);
    let mut b = std::collections::hash_map::DefaultHasher::new();
    0x5eedu64.hash(&mut b);
    m.hash(&mut b);
    (a.finish(), b.finish())
}

fn explore(rules: JoinRules, depth: usize) -> Seen {
    let all = steps();
    let start = J::new(world(), rules);
    let first = id(&start, FIRST);
    let mut seen = Seen::default();
    let mut visited: HashSet<(u64, u64)> = HashSet::new();
    visited.insert(print(&start));
    let mut layer = vec![(start, Vec::new())];
    for _ in 0..depth {
        let mut next = Vec::new();
        for (state, path) in &layer {
            for step in &all {
                let mut m = state.clone();
                let outcome = match m.step(*step) {
                    Ok(outcome) => outcome,
                    Err(JoinError::NotEnabled) => continue,
                    Err(JoinError::Internal) => panic!("{step:?} after {path:?}"),
                };
                let mut path = path.clone();
                path.push(*step);
                seen.waiting += usize::from(outcome == JoinOutcome::Waiting);
                seen.faults += usize::from(outcome == JoinOutcome::Fault);
                let touched =
                    matches!(step, JoinStep::DeviceTouch { .. }) && outcome == JoinOutcome::Loaded;
                seen.late += usize::from(touched && m.caps().attached_to(first).is_none());
                let retype = matches!(
                    step,
                    JoinStep::Call {
                        call: Call::Retype { .. },
                        ..
                    }
                );
                seen.remade += usize::from(retype && outcome == JoinOutcome::Done);
                if let Err(broken) = m.check() {
                    seen.broken.get_or_insert((broken, path));
                    return seen;
                }
                if visited.insert(print(&m)) {
                    seen.states += 1;
                    next.push((m, path));
                }
            }
        }
        layer = next;
    }
    seen
}

/// What the IOMMU read of a device's entry leads to the domain's top
/// table. A call that changes that table under an attached device
/// waits for the IOMMU, also one that only puts a table in; with no
/// device attached the same call waits for nothing.
#[test]
fn a_top_table_put_in_under_a_device_waits_for_the_iommu() {
    let settle = |m: &mut J| {
        assert_eq!(
            m.step(JoinStep::Serve { core: 1 }),
            Ok(JoinOutcome::Stepped)
        );
        assert_eq!(m.step(JoinStep::IommuServe), Ok(JoinOutcome::Stepped));
        assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    };
    let put_in = Call::MapTable {
        table: root(TABLE),
        space: root(DOMAIN),
    };
    let make = Call::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::PageTable,
        size_bits: 0,
        dst: root(TABLE),
    };
    for attached in [true, false] {
        let mut s = world();
        if !attached {
            s.detach_from(root(DOMAIN), root(FIRST)).unwrap();
        }
        let mut m = J::new(s, JoinRules::SPEC);
        let first = id(&m, FIRST);
        assert_eq!(
            m.step(TOUCH).is_ok_and(|o| o == JoinOutcome::Loaded),
            attached
        );
        assert_eq!(call(&mut m, 0, delete(TABLE)), JoinOutcome::Waiting);
        // The device may still get through by what the IOMMU read.
        assert_eq!(m.device_remembers(first).is_some(), attached);
        settle(&mut m);
        assert_eq!(m.device_remembers(first), None);
        assert_eq!(call(&mut m, 0, make), JoinOutcome::Done);
        let outcome = call(&mut m, 0, put_in);
        if attached {
            assert_eq!(outcome, JoinOutcome::Waiting);
            settle(&mut m);
        } else {
            assert_eq!(outcome, JoinOutcome::Done);
        }
        m.check().unwrap();
    }
}

/// Every interleaving of that many steps keeps every invariant: the
/// IOMMU remembers no domain for a device that a returned call took
/// from it, holds nothing of a domain no device is attached to, and
/// no memory a device can still reach is made into something else.
#[test]
fn every_short_interleaving_with_devices_keeps_every_invariant() {
    let seen = explore(JoinRules::SPEC, 7);
    assert!(seen.broken.is_none(), "{:?}", seen.broken);
    // The enumeration went where the rules matter.
    assert!(seen.states > 15_000, "{seen:?}");
    assert!(seen.waiting > 0 && seen.late > 0 && seen.faults > 0 && seen.remade > 0);
}

/// With the wait for a detach off, the enumeration finds a device
/// that goes on through a domain it was taken from; with the IOMMU
/// never asked, the same and more.
#[test]
fn a_detach_that_does_not_wait_is_found() {
    for rules in [
        JoinRules {
            detach_waits: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            iommu_answers: false,
            ..JoinRules::SPEC
        },
    ] {
        let seen = explore(rules, 4);
        let (broken, path) = seen.broken.unwrap_or_else(|| panic!("{rules:?}"));
        assert!(
            matches!(broken, JoinBroken::StaleDevice),
            "{broken:?} after {path:?}"
        );
    }
}
