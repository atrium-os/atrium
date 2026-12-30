//! Interrupt handlers with cores and the IOMMU each remembering what
//! they last read (hardware layer design §5e, H5-16): every short
//! interleaving of issuing, binding, answering, the capabilities
//! going, a device raising its interrupt and a core taking it.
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
use std::hash::{Hash, Hasher};

use columen_model::KernelCall as Call;
use columen_model::{
    Error, JoinBroken, JoinError, JoinOutcome, JoinRules, JoinStep, Joined, Kind, ObjId, Rights,
    SlotRef, State, MOST_UNANSWERED, NO_VECTOR, REFUSED,
};

type S = State<16, 16>;
type J = Joined<16, 16, 2>;

const fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: ObjId(0),
        index,
    }
}

/// The driver's copy of the first group's capability.
const DRIVER: u16 = 2;
const NTFN: u16 = 3;
const HANDLER: u16 = 4;
const SECOND: u16 = 5;
const SPARE: u16 = 6;
/// The two groups, where the kernel puts them at boot.
const GROUP_0: u16 = 13;
const GROUP_1: u16 = 12;
const BIG: u32 = u32::MAX;
/// The core the interrupts go to.
const TARGET: usize = 1;
const TARGET_CORE: u8 = 1;

/// A driver's copy of the first group's capability and a notification.
/// Each core has `vectors` vectors for handlers.
fn world(vectors: u8) -> S {
    let mut s = S::boot_full(16)
        .unwrap()
        .with_groups(2)
        .unwrap()
        .with_irq_control()
        .unwrap()
        .with_vectors(vectors);
    assert_eq!(s.group_slot(0), Some(root(GROUP_0)));
    assert_eq!(s.group_slot(1), Some(root(GROUP_1)));
    let u = S::BOOT_UNTYPED_SLOT;
    s.copy(root(GROUP_0), root(DRIVER), Rights::ALL).unwrap();
    s.retype(u, Kind::Notification, 0, &[root(NTFN)]).unwrap();
    s.check().unwrap();
    s
}

fn id(m: &J, slot: u16) -> ObjId {
    m.caps().cap(root(slot)).unwrap().unwrap().obj
}

fn call(m: &mut J, core: usize, call: Call) -> JoinOutcome {
    m.step(JoinStep::Call { core, call }).unwrap()
}

/// A handler for entry 0 of the group whose capability is in
/// `device`, on the target core.
fn issue(m: &J, device: u16, dst: u16) -> Call {
    Call::IssueHandler {
        control: m.caps().irq_control_slot().unwrap(),
        untyped: S::BOOT_UNTYPED_SLOT,
        device: root(device),
        span: (0, 1),
        core: TARGET_CORE,
        dst: root(dst),
    }
}
fn bind(handler: u16) -> Call {
    Call::SetNotification {
        handler: root(handler),
        notification: root(NTFN),
    }
}
fn delete(slot: u16) -> Call {
    Call::Delete {
        slot: root(slot),
        budget: BIG,
    }
}
fn revoke(slot: u16) -> Call {
    Call::Revoke {
        slot: root(slot),
        budget: BIG,
    }
}
const fn fire(group: u16) -> JoinStep {
    JoinStep::Fire { group, index: 0 }
}
const fn cached(group: u16) -> JoinStep {
    JoinStep::CachedFire { group, index: 0 }
}
const fn arrive(vector: u8) -> JoinStep {
    JoinStep::Arrive {
        core: TARGET,
        vector,
    }
}
const STEPPED: Result<JoinOutcome, JoinError> = Ok(JoinOutcome::Stepped);
const NOT: Result<JoinOutcome, JoinError> = Err(JoinError::NotEnabled);

/// The driver's handler, bound to the notification.
fn bound(vectors: u8, rules: JoinRules) -> J {
    let mut m = J::new(world(vectors), rules);
    let make = issue(&m, DRIVER, HANDLER);
    assert_eq!(call(&mut m, 0, make), JoinOutcome::Done);
    assert_eq!(call(&mut m, 0, bind(HANDLER)), JoinOutcome::Done);
    m.check().unwrap();
    m
}

#[test]
fn an_interrupt_goes_by_the_iommus_entry_to_the_cores_vector_and_the_handler() {
    let mut m = J::new(world(2), JoinRules::SPEC);
    assert_eq!(m.step(fire(0)), NOT);
    let make = issue(&m, DRIVER, HANDLER);
    assert_eq!(call(&mut m, 0, make), JoinOutcome::Done);
    let (h, n) = (id(&m, HANDLER), id(&m, NTFN));
    // The call wrote the target core's page.
    assert_eq!(m.vector_names(TARGET, 0), Some(h));
    assert_eq!(m.vector_names(0, 0), None);
    m.check().unwrap();
    // Without a notification the entry is off.
    assert_eq!(m.step(fire(0)), NOT);
    assert_eq!(call(&mut m, 0, bind(HANDLER)), JoinOutcome::Done);
    assert_eq!(m.step(fire(1)), NOT);
    assert_eq!(m.step(cached(0)), NOT);
    assert_eq!(m.step(arrive(0)), NOT);
    assert_eq!(m.step(fire(0)), STEPPED);
    assert_eq!(m.irq_remembered(0, 0), Some((TARGET_CORE, 0)));
    assert!(m.is_flying(TARGET, 0));
    assert_eq!(m.caps().bits_of(n), 0);
    m.check().unwrap();
    assert_eq!(m.step(arrive(1)), NOT);
    assert_eq!(m.step(arrive(0)), STEPPED);
    assert_eq!(m.caps().bits_of(n), 1);
    assert_eq!(m.caps().irq_state(h), Some((true, 0, false)));
    assert_eq!(m.step(arrive(0)), NOT);
    // The next goes by what the IOMMU remembers, and is only counted.
    assert_eq!(m.step(cached(0)), STEPPED);
    assert_eq!(m.step(arrive(0)), STEPPED);
    assert_eq!(m.caps().irq_state(h), Some((true, 1, false)));
    assert_eq!(
        call(
            &mut m,
            0,
            Call::Ack {
                handler: root(HANDLER)
            }
        ),
        JoinOutcome::Done
    );
    assert_eq!(m.caps().irq_state(h), Some((false, 0, false)));
    m.check().unwrap();
}

/// The handler for what the IOMMU refuses the first group (kernel
/// spec §7.5).
fn listens(m: &J, device: u16, dst: u16) -> Call {
    let mut call = issue(m, device, dst);
    if let Call::IssueHandler { span, core, .. } = &mut call {
        (*span, *core) = ((REFUSED, 1), 0);
    }
    call
}
fn refused(core: usize, groups: u64) -> JoinStep {
    JoinStep::Refused { core, groups }
}

/// A handler for a group's refused accesses is one like any other, but
/// that it takes no vector and the kernel signals it itself.
#[test]
fn a_refused_access_signals_the_handler_for_it_and_takes_no_vector() {
    // One vector a core: the driver's own handler has it.
    let mut m = bound(1, JoinRules::SPEC);
    let make = listens(&m, DRIVER, SECOND);
    assert_eq!(call(&mut m, 0, make), JoinOutcome::Done);
    m.check().unwrap();
    let (h, n) = (id(&m, SECOND), id(&m, NTFN));
    assert_eq!(m.caps().irq_of(h).unwrap().vector, NO_VECTOR);
    // One for a group, on no other core, and not with an entry.
    let again = listens(&m, DRIVER, SPARE);
    assert_eq!(
        call(&mut m, 0, again),
        JoinOutcome::Refused(Error::AlreadyBound)
    );
    for (span, core) in [
        ((REFUSED, 1), 1),
        ((REFUSED, 2), 0),
        ((REFUSED - 1, 2), 0),
        ((REFUSED + 1, 1), 0),
    ] {
        let mut wrong = listens(&m, GROUP_1, SPARE);
        if let Call::IssueHandler {
            span: s, core: c, ..
        } = &mut wrong
        {
            (*s, *c) = (span, core);
        }
        assert_eq!(
            call(&mut m, 0, wrong),
            JoinOutcome::Refused(Error::BadArgument),
            "{span:?} on core {core}"
        );
    }
    // Nobody hears, and the IOMMU is not to say, before it is bound.
    assert!(!m.caps().listens(0));
    assert_eq!(m.step(refused(0, 1)), STEPPED);
    assert_eq!(m.caps().bits_of(n), 0);
    assert_eq!(call(&mut m, 0, bind(SECOND)), JoinOutcome::Done);
    assert!(m.caps().listens(0) && !m.caps().listens(1));
    // Another group's is nobody's; no device can name the index.
    assert_eq!(m.step(refused(0, 2)), STEPPED);
    assert_eq!(m.caps().bits_of(n), 0);
    let named = JoinStep::Fire {
        group: 0,
        index: REFUSED,
    };
    assert_eq!(m.step(named), NOT);
    // One signal until it is answered, whichever core reads the log;
    // then counted, and at the limit the IOMMU is to be quiet.
    assert_eq!(m.step(refused(1, 3)), STEPPED);
    assert_eq!(m.caps().bits_of(n), 1);
    for n in 1..=MOST_UNANSWERED {
        assert!(m.caps().listens(0));
        assert_eq!(m.step(refused(0, 1)), STEPPED);
        let state = Some((true, n, n == MOST_UNANSWERED));
        assert_eq!(m.caps().irq_state(h), state);
        m.check().unwrap();
    }
    assert!(!m.caps().listens(0));
    let ack = Call::Ack {
        handler: root(SECOND),
    };
    assert_eq!(call(&mut m, 0, ack), JoinOutcome::Done);
    assert!(m.caps().listens(0));
    // The driver's interrupts were not touched by any of it.
    assert_eq!(m.step(fire(0)), STEPPED);
    assert_eq!(m.step(arrive(0)), STEPPED);
    m.check().unwrap();
}

/// The step that takes the device or the notification takes the handler
/// for its refused accesses too, and an event read after it, or before
/// the IOMMU has answered, tells nobody. Another is made only when it
/// has: what is in the log by then can be told from what comes.
#[test]
fn a_refused_access_read_after_the_revoke_is_told_to_nobody() {
    for gone in [GROUP_0, NTFN] {
        let mut m = J::new(world(1), JoinRules::SPEC);
        let make = listens(&m, DRIVER, HANDLER);
        assert_eq!(call(&mut m, 0, make), JoinOutcome::Done);
        assert_eq!(call(&mut m, 0, bind(HANDLER)), JoinOutcome::Done);
        let h = id(&m, HANDLER);
        assert_eq!(call(&mut m, 0, revoke(gone)), JoinOutcome::Waiting);
        assert_eq!(m.caps().irq_of(h), None);
        m.check().unwrap();
        // The core that revoked waits in the kernel; the other reads.
        assert_eq!(m.step(refused(0, 1)), NOT);
        assert_eq!(m.step(refused(1, 1)), STEPPED);
        assert_eq!(m.caps().irq_state(h), Some((false, 0, false)));
        assert_eq!(m.caps().bits_of(id(&m, NTFN)), 0);
        let again = listens(&m, GROUP_0, SPARE);
        assert_eq!(call(&mut m, 1, again), JoinOutcome::Busy);
        assert_eq!(m.step(JoinStep::IommuServe), STEPPED);
        let _ = m.step(JoinStep::Serve { core: 1 });
        assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
        let again = listens(&m, GROUP_0, SPARE);
        assert_eq!(call(&mut m, 1, again), JoinOutcome::Done);
        m.check().unwrap();
    }
}

/// Review finding C-H5-32, with the machine: the call that takes the
/// device from the driver returns when the IOMMU has forgotten the
/// entry and the core its vector, and from the step the capability
/// went nothing reaches the driver's notification.
#[test]
fn revoking_the_device_waits_for_the_iommu_and_the_cores_and_delivers_nothing_meanwhile() {
    let mut m = bound(2, JoinRules::SPEC);
    let (h, n) = (id(&m, HANDLER), id(&m, NTFN));
    assert_eq!(m.step(fire(0)), STEPPED);
    assert_eq!(m.step(arrive(0)), STEPPED);
    assert_eq!(
        call(
            &mut m,
            0,
            Call::Ack {
                handler: root(HANDLER)
            }
        ),
        JoinOutcome::Done
    );
    assert_eq!(m.caps().bits_of(n), 1);
    assert_eq!(call(&mut m, 0, revoke(GROUP_0)), JoinOutcome::Waiting);
    m.check().unwrap();
    assert_eq!(m.caps().irq_of(h), None);
    // The table says no; the IOMMU has not heard, and the core's page
    // still names the handler.
    assert_eq!(m.step(fire(0)), NOT);
    assert_eq!(m.irq_remembered(0, 0), Some((TARGET_CORE, 0)));
    assert_eq!(m.vector_names(TARGET, 0), Some(h));
    assert_eq!(m.step(cached(0)), STEPPED);
    assert_eq!(m.step(arrive(0)), STEPPED);
    // Nothing reached the notification, and nothing is pending.
    assert_eq!(m.caps().bits_of(n), 1);
    assert_eq!(m.caps().irq_state(h), Some((false, 0, false)));
    m.check().unwrap();
    assert_eq!(m.step(JoinStep::Serve { core: TARGET }), STEPPED);
    assert_eq!(m.vector_names(TARGET, 0), None);
    // One more on its way arrives at a vector that is nobody's.
    assert_eq!(m.step(cached(0)), STEPPED);
    assert_eq!(m.step(arrive(0)), STEPPED);
    assert_eq!(m.caps().bits_of(n), 1);
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), NOT);
    assert_eq!(m.step(JoinStep::IommuServe), STEPPED);
    assert_eq!(m.irq_remembered(0, 0), None);
    assert_eq!(m.step(cached(0)), NOT);
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    m.check().unwrap();
    // The handler is still the driver's object, bound to nothing.
    assert_eq!(id(&m, HANDLER), h);
    assert_eq!(
        call(
            &mut m,
            0,
            Call::Ack {
                handler: root(HANDLER)
            }
        ),
        JoinOutcome::Refused(Error::NotMapped)
    );
}

/// A handler's memory stays until every core has taken it out of its
/// page: an arrival reads the handler the page names.
#[test]
fn a_deleted_handler_stays_until_the_record_is_retired() {
    let mut m = bound(2, JoinRules::SPEC);
    let h = id(&m, HANDLER);
    assert_eq!(m.step(fire(0)), STEPPED);
    assert_eq!(call(&mut m, 0, delete(HANDLER)), JoinOutcome::Waiting);
    m.check().unwrap();
    assert_eq!(m.caps().caps_to(h), 0);
    assert_eq!(m.vector_names(TARGET, 0), Some(h));
    assert_eq!(m.step(arrive(0)), STEPPED);
    m.check().unwrap();
    assert_eq!(m.step(JoinStep::IommuServe), STEPPED);
    assert_eq!(m.step(JoinStep::Serve { core: TARGET }), STEPPED);
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    m.check().unwrap();
    // The caller's own core forgets at once: a handler on core 0,
    // deleted from core 0.
    let make = Call::IssueHandler {
        control: m.caps().irq_control_slot().unwrap(),
        untyped: S::BOOT_UNTYPED_SLOT,
        device: root(DRIVER),
        span: (0, 1),
        core: 0,
        dst: root(HANDLER),
    };
    assert_eq!(call(&mut m, 0, make), JoinOutcome::Done);
    assert!(m.vector_names(0, 0).is_some());
    assert_eq!(call(&mut m, 0, delete(HANDLER)), JoinOutcome::Waiting);
    assert_eq!(m.vector_names(0, 0), None);
    m.check().unwrap();
}

/// A core with one vector: the vector of a handler that went is given
/// to the next only when the record is retired, because until then
/// the IOMMU may send the first group's interrupt to it.
#[test]
fn a_vector_is_given_again_only_when_the_record_is_retired() {
    for waits in [true, false] {
        let rules = JoinRules {
            vector_waits: waits,
            ..JoinRules::SPEC
        };
        let mut m = bound(1, rules);
        // A second handler has no vector.
        let other = issue(&m, GROUP_1, SECOND);
        assert_eq!(
            call(&mut m, 0, other),
            JoinOutcome::Refused(Error::NoVector)
        );
        assert_eq!(m.step(fire(0)), STEPPED);
        assert_eq!(call(&mut m, TARGET, delete(HANDLER)), JoinOutcome::Waiting);
        assert_eq!(m.vector_names(TARGET, 0), None);
        m.check().unwrap();
        let outcome = call(&mut m, 0, other);
        if waits {
            assert_eq!(outcome, JoinOutcome::Busy);
            m.check().unwrap();
            assert_eq!(m.step(JoinStep::IommuServe), STEPPED);
            assert_eq!(m.step(JoinStep::Serve { core: 0 }), STEPPED);
            assert_eq!(call(&mut m, 0, other), JoinOutcome::Busy);
            assert_eq!(
                m.step(JoinStep::Resume { core: TARGET }),
                Ok(JoinOutcome::Done)
            );
            assert_eq!(call(&mut m, 0, other), JoinOutcome::Done);
            m.check().unwrap();
        } else {
            // The first group's device now fires the second group's
            // handler.
            assert_eq!(outcome, JoinOutcome::Done);
            assert_eq!(m.check(), Err(JoinBroken::CrossedInterrupt));
        }
    }
}

/// A group's entry is given again only when the record that took
/// the last handler out is retired: until the IOMMU has answered,
/// what it remembers of the index would stand for the new handler.
#[test]
fn an_entry_is_given_again_only_when_the_record_is_retired() {
    for waits in [true, false] {
        let rules = JoinRules {
            entry_waits: waits,
            ..JoinRules::SPEC
        };
        let mut m = bound(2, rules);
        assert_eq!(m.step(fire(0)), STEPPED);
        assert_eq!(call(&mut m, 0, delete(HANDLER)), JoinOutcome::Waiting);
        let again = issue(&m, DRIVER, HANDLER);
        if !waits {
            assert_eq!(call(&mut m, TARGET, again), JoinOutcome::Done);
            assert_eq!(m.check(), Err(JoinBroken::CrossedInterrupt));
            continue;
        }
        assert_eq!(call(&mut m, TARGET, again), JoinOutcome::Busy);
        assert_eq!(m.step(JoinStep::IommuServe), STEPPED);
        assert_eq!(call(&mut m, TARGET, again), JoinOutcome::Busy);
        assert_eq!(m.step(JoinStep::Serve { core: TARGET }), STEPPED);
        assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
        assert_eq!(call(&mut m, TARGET, again), JoinOutcome::Done);
        // Its vector is the other one: they go round.
        assert_eq!(m.caps().irq_of(id(&m, HANDLER)).unwrap().vector, 1);
        m.check().unwrap();
    }
}

#[test]
fn a_storm_is_counted_without_end_and_the_entry_is_off_until_the_answer() {
    let mut m = bound(2, JoinRules::SPEC);
    let (h, n) = (id(&m, HANDLER), id(&m, NTFN));
    assert_eq!(m.step(fire(0)), STEPPED);
    assert_eq!(m.step(arrive(0)), STEPPED);
    for _ in 0..MOST_UNANSWERED {
        assert_eq!(m.step(fire(0)), STEPPED);
        assert_eq!(m.step(arrive(0)), STEPPED);
        m.check().unwrap();
    }
    assert_eq!(m.caps().irq_state(h), Some((true, MOST_UNANSWERED, true)));
    // The table's entry is off. What the IOMMU remembers still
    // arrives, and changes nothing.
    assert_eq!(m.step(fire(0)), NOT);
    let before = m.clone();
    assert_eq!(m.step(cached(0)), STEPPED);
    assert_eq!(m.step(arrive(0)), STEPPED);
    assert!(m == before);
    assert_eq!(m.caps().bits_of(n), 1);
    assert_eq!(
        call(
            &mut m,
            0,
            Call::Ack {
                handler: root(HANDLER)
            }
        ),
        JoinOutcome::Done
    );
    assert_eq!(m.step(fire(0)), STEPPED);
    assert_eq!(m.step(arrive(0)), STEPPED);
    assert_eq!(m.caps().irq_state(h), Some((true, 0, false)));
    m.check().unwrap();
}

/// A core in the kernel takes no interrupt: it arrives when the core
/// is out again.
#[test]
fn a_core_that_waits_in_the_kernel_takes_the_interrupt_afterwards() {
    let mut m = bound(2, JoinRules::SPEC);
    let n = id(&m, NTFN);
    assert_eq!(m.step(fire(0)), STEPPED);
    let copy = Call::Copy {
        src: root(GROUP_1),
        dst: root(SPARE),
        mask: Rights::ALL,
    };
    assert_eq!(call(&mut m, TARGET, copy), JoinOutcome::Done);
    assert_eq!(call(&mut m, TARGET, delete(SPARE)), JoinOutcome::Done);
    // A call of the target core that has to wait.
    let second = issue(&m, GROUP_1, SECOND);
    assert_eq!(call(&mut m, 0, second), JoinOutcome::Done);
    assert_eq!(call(&mut m, TARGET, delete(SECOND)), JoinOutcome::Waiting);
    assert_eq!(m.step(arrive(0)), NOT);
    assert_eq!(m.step(JoinStep::IommuServe), STEPPED);
    assert_eq!(m.step(JoinStep::Serve { core: 0 }), STEPPED);
    assert_eq!(
        m.step(JoinStep::Resume { core: TARGET }),
        Ok(JoinOutcome::Done)
    );
    assert_eq!(m.step(arrive(0)), STEPPED);
    assert_eq!(m.caps().bits_of(n), 1);
    m.check().unwrap();
}

fn steps(m: &J) -> Vec<JoinStep> {
    let calls = [
        issue(m, DRIVER, HANDLER),
        issue(m, GROUP_1, SECOND),
        bind(HANDLER),
        bind(SECOND),
        Call::Ack {
            handler: root(HANDLER),
        },
        delete(HANDLER),
        delete(SECOND),
        delete(DRIVER),
        delete(NTFN),
        revoke(GROUP_0),
        Call::Copy {
            src: root(GROUP_0),
            dst: root(DRIVER),
            mask: Rights::ALL,
        },
        // Memory comes back as a new object.
        Call::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::Notification,
            size_bits: 0,
            dst: root(SPARE),
        },
    ];
    let mut out = Vec::new();
    for core in 0..2 {
        for call in &calls {
            out.push(JoinStep::Call { core, call: *call });
        }
        out.push(JoinStep::Serve { core });
        out.push(JoinStep::Resume { core });
    }
    for group in 0..2 {
        out.push(fire(group));
        out.push(cached(group));
    }
    out.push(arrive(0));
    out.push(arrive(1));
    out.push(JoinStep::IommuServe);
    out
}

#[derive(Default, Debug)]
struct Seen {
    states: usize,
    broken: Option<(JoinBroken, Vec<JoinStep>)>,
    /// Calls that had to wait.
    waiting: usize,
    /// Calls that were told to come again.
    busy: usize,
    /// An interrupt went by what the IOMMU remembered while the table
    /// said no.
    late: usize,
    /// An arrival that reached a notification.
    delivered: usize,
    /// An arrival that reached none.
    dropped: usize,
}

fn print(m: &J) -> (u64, u64) {
    let mut a = std::collections::hash_map::DefaultHasher::new();
    m.hash(&mut a);
    let mut b = std::collections::hash_map::DefaultHasher::new();
    0x5eedu64.hash(&mut b);
    m.hash(&mut b);
    (a.finish(), b.finish())
}

fn explore(start: J, depth: usize) -> Seen {
    let all = steps(&start);
    let n = id(&start, NTFN);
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
                seen.busy += usize::from(outcome == JoinOutcome::Busy);
                if let JoinStep::CachedFire { group, index } = *step {
                    seen.late += usize::from(m.caps().handler_for(group, index).is_none());
                }
                if matches!(step, JoinStep::Arrive { .. }) {
                    let reached = m.caps().bits_of(n) != state.caps().bits_of(n);
                    seen.delivered += usize::from(reached);
                    seen.dropped += usize::from(!reached);
                }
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

/// Every interleaving of seven steps from a bound handler, on cores
/// with one vector each (so that a vector is asked for again at once)
/// and with two.
#[test]
fn every_short_interleaving_keeps_what_the_machine_remembers_true() {
    for vectors in [1, 2] {
        let seen = explore(bound(vectors, JoinRules::SPEC), 7);
        assert_eq!(seen.broken, None);
        println!("vectors {vectors}: {seen:?}");
        assert!(seen.states > 1000, "{seen:?}");
        assert!(seen.waiting > 0 && seen.busy > 0, "{seen:?}");
        assert!(
            seen.late > 0 && seen.delivered > 0 && seen.dropped > 0,
            "{seen:?}"
        );
    }
}

/// Each rule is needed: without it a short interleaving breaks.
#[test]
fn without_a_rule_a_short_interleaving_breaks() {
    let rules = JoinRules {
        irq_waits: false,
        ..JoinRules::SPEC
    };
    let seen = explore(bound(2, rules), 3);
    let (broken, path) = seen.broken.unwrap();
    println!("irq_waits: {broken:?} after {path:?}");
    assert!(matches!(
        broken,
        JoinBroken::FreedHandler | JoinBroken::StaleVector | JoinBroken::StaleInterrupt
    ));
    let rules = JoinRules {
        vector_waits: false,
        ..JoinRules::SPEC
    };
    let seen = explore(bound(1, rules), 4);
    let (broken, path) = seen.broken.unwrap();
    println!("vector_waits: {broken:?} after {path:?}");
    assert_eq!(broken, JoinBroken::CrossedInterrupt);
    let rules = JoinRules {
        entry_waits: false,
        ..JoinRules::SPEC
    };
    let seen = explore(bound(2, rules), 4);
    let (broken, path) = seen.broken.unwrap();
    println!("entry_waits: {broken:?} after {path:?}");
    assert_eq!(broken, JoinBroken::CrossedInterrupt);
}

mod queued {
    //! With queues of ready threads: a driver's thread waits for its
    //! interrupt on a core that has halted.
    use super::{Call, JoinBroken, JoinOutcome, JoinRules, JoinStep, Kind, ObjId, STEPPED};
    use columen_model::{Joined, Rights, SlotAddr, SlotRef, State};

    const CN: usize = 24;
    type S = State<20, CN>;
    type J = Joined<20, CN, 2>;

    const fn root(index: u16) -> SlotRef {
        SlotRef {
            cnode: ObjId(0),
            index,
        }
    }
    const MANAGER: u16 = 2;
    const DRIVER: u16 = 3;
    const TIME_M: u16 = 4;
    const TIME_D: u16 = 5;
    const SPACE: u16 = 6;
    const TABLE: u16 = 7;
    const NTFN: u16 = 8;
    const HANDLER: u16 = 9;
    const DEVICE: u16 = 10;

    /// The manager runs on core 0 and the driver on core 1; the driver
    /// has a handler for its device's interrupt, on its own core.
    fn world(rules: JoinRules) -> J {
        let mut s = S::boot_with_sched(18)
            .unwrap()
            .with_groups(1)
            .unwrap()
            .with_irq_control()
            .unwrap();
        let u = S::BOOT_UNTYPED_SLOT;
        s.retype(u, Kind::Thread, 0, &[root(MANAGER), root(DRIVER)])
            .unwrap();
        s.retype(u, Kind::SchedContext, 0, &[root(TIME_M), root(TIME_D)])
            .unwrap();
        s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
        s.retype(u, Kind::PageTable, 0, &[root(TABLE)]).unwrap();
        s.map_table(root(TABLE), root(SPACE)).unwrap();
        s.retype(u, Kind::Notification, 0, &[root(NTFN)]).unwrap();
        s.copy(s.group_slot(0).unwrap(), root(DEVICE), Rights::ALL)
            .unwrap();
        for (thread, time, core) in [(MANAGER, TIME_M, 0), (DRIVER, TIME_D, 1)] {
            s.set_space(root(thread), root(SPACE)).unwrap();
            s.set_root(root(thread), S::ROOT_CNODE_SLOT, 0).unwrap();
            s.bind_sched(root(thread), root(time)).unwrap();
            s.configure_sched_on(S::sched_control_slot(), root(time), true, core)
                .unwrap();
            s.resume(root(thread)).unwrap();
        }
        s.check().unwrap();
        let control = s.irq_control_slot().unwrap();
        let mut m = J::new(s, rules).with_queues();
        for core in 0..2 {
            assert_eq!(m.step(JoinStep::Take { core }), STEPPED);
        }
        let make = Call::IssueHandler {
            control,
            untyped: u,
            device: root(DEVICE),
            span: (0, 1),
            core: 1,
            dst: root(HANDLER),
        };
        let bind = Call::SetNotification {
            handler: root(HANDLER),
            notification: root(NTFN),
        };
        for call in [make, bind] {
            assert_eq!(
                m.step(JoinStep::Call { core: 0, call }),
                Ok(JoinOutcome::Done)
            );
        }
        m.check().unwrap();
        m
    }

    const WAIT: JoinStep = JoinStep::Call {
        core: 1,
        call: Call::Wait {
            at: SlotAddr {
                via: None,
                index: NTFN,
            },
        },
    };
    const FIRE: JoinStep = JoinStep::Fire { group: 0, index: 0 };
    const ARRIVE: JoinStep = JoinStep::Arrive { core: 1, vector: 0 };

    /// The interrupt ends the halt, and the driver runs with the bit.
    #[test]
    fn an_interrupt_wakes_the_halted_core_its_driver_waits_on() {
        let mut m = world(JoinRules::SPEC);
        let driver = m.caps().cap(root(DRIVER)).unwrap().unwrap().obj;
        assert_eq!(m.running(1), Some(driver));
        assert_eq!(m.step(WAIT), Ok(JoinOutcome::Done));
        m.check().unwrap();
        assert_eq!(m.running(1), None);
        assert!(m.is_idle(1));
        assert_eq!(m.step(FIRE), STEPPED);
        // Between setting its idle word and halting, the core has
        // interrupts off: the arrival waits for the halt.
        assert_eq!(m.step(ARRIVE), Err(super::JoinError::NotEnabled));
        assert_eq!(m.step(JoinStep::Halt { core: 1 }), STEPPED);
        assert!(m.is_halted(1));
        m.check().unwrap();
        assert_eq!(m.step(ARRIVE), STEPPED);
        m.check().unwrap();
        assert!(!m.is_idle(1));
        assert_eq!(m.running(1), Some(driver));
        // An arrival while the driver runs is kept for its next wait.
        let ack = Call::Ack {
            handler: root(HANDLER),
        };
        assert_eq!(
            m.step(JoinStep::Call { core: 1, call: ack }),
            Ok(JoinOutcome::Done)
        );
        assert_eq!(m.step(FIRE), STEPPED);
        assert_eq!(m.step(ARRIVE), STEPPED);
        assert_eq!(m.running(1), Some(driver));
        assert_eq!(m.step(WAIT), Ok(JoinOutcome::Done));
        assert_eq!(m.running(1), Some(driver));
        m.check().unwrap();
    }

    /// Every interleaving of the driver waiting and answering, the
    /// device firing, the core halting and the manager taking the
    /// device away: no wake-up is lost and nothing stale is left.
    #[test]
    fn no_interleaving_of_waiting_firing_and_halting_loses_the_wake_up() {
        use std::collections::HashSet;
        use std::hash::{DefaultHasher, Hash, Hasher};
        let start = world(JoinRules::SPEC);
        let group = start.caps().group_slot(0).unwrap();
        let mut all = vec![
            WAIT,
            FIRE,
            ARRIVE,
            JoinStep::CachedFire { group: 0, index: 0 },
            JoinStep::IommuServe,
            JoinStep::Call {
                core: 1,
                call: Call::Ack {
                    handler: root(HANDLER),
                },
            },
            JoinStep::Call {
                core: 0,
                call: Call::Revoke {
                    slot: group,
                    budget: u32::MAX,
                },
            },
        ];
        for core in 0..2 {
            all.push(JoinStep::Serve { core });
            all.push(JoinStep::Resume { core });
            all.push(JoinStep::Halt { core });
            all.push(JoinStep::Take { core });
        }
        let print = |m: &J| {
            let mut a = DefaultHasher::new();
            m.hash(&mut a);
            let mut b = DefaultHasher::new();
            0x5eedu64.hash(&mut b);
            m.hash(&mut b);
            (a.finish(), b.finish())
        };
        let mut visited: HashSet<(u64, u64)> = HashSet::new();
        visited.insert(print(&start));
        let mut layer = vec![(start, Vec::new())];
        let (mut states, mut woken) = (0usize, 0usize);
        for _ in 0..200 {
            let mut next = Vec::new();
            for (state, path) in &layer {
                for step in &all {
                    let mut m = state.clone();
                    match m.step(*step) {
                        Ok(_) => {}
                        Err(super::JoinError::NotEnabled) => continue,
                        Err(super::JoinError::Internal) => panic!("{step:?} after {path:?}"),
                    }
                    let mut path: Vec<JoinStep> = path.clone();
                    path.push(*step);
                    let broken: Result<(), JoinBroken> = m.check();
                    assert_eq!(broken, Ok(()), "{path:?}");
                    woken += usize::from(
                        *step == ARRIVE && state.is_halted(1) && m.running(1).is_some(),
                    );
                    if visited.insert(print(&m)) {
                        states += 1;
                        next.push((m, path));
                    }
                }
            }
            layer = next;
            if layer.is_empty() {
                break;
            }
        }
        println!("{states} states, {woken} wake-ups of a halted core");
        // Every state there is was looked at.
        assert!(layer.is_empty());
        assert!(states > 50 && woken > 0);
    }
}
