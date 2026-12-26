//! Calls, receives and answers made by threads that cores run (kernel
//! spec §5.5 with §6.1.2 and §3.3): a thread that blocks leaves its
//! core, a thread that is woken runs nowhere until it is dispatched,
//! and a thread destroyed in steps stays while a core may still run it.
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
    KernelCall as Call, Kind, ObjId, Progress, Rights, SlotAddr, SlotRef, State, Wait,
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
// The root task's CNode, which is also the server's root: the caller A
// and the server B, their time, their address space with a table, the
// endpoint, the Reply object, the caller's home CNode, a frame, and the
// slots the server receives into and keeps free.
const A: u16 = 2;
const B: u16 = 3;
const TIME_A: u16 = 4;
const TIME_B: u16 = 5;
const SPACE: u16 = 6;
const EP: u16 = 7;
const REPLY: u16 = 8;
const HOME: u16 = 9;
const FRAME: u16 = 10;
const TABLE: u16 = 11;
const IN: u16 = 12;
// The caller's home CNode, its root: its endpoint capability (badge
// 1), a capability to the frame with a mapping of its own, and the slot
// for what comes back.
const VIA: u16 = 0;
const GIFT: u16 = 1;
const BACK: u16 = 2;
const BIG: u32 = u32::MAX;

fn obj(s: &S, r: SlotRef) -> ObjId {
    s.cap(r).unwrap().unwrap().obj
}

fn world() -> S {
    let mut s = S::boot_with_sched(18).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::Thread, 0, &[root(A), root(B)]).unwrap();
    s.retype(u, Kind::SchedContext, 0, &[root(TIME_A), root(TIME_B)])
        .unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    s.retype(u, Kind::Endpoint, 0, &[root(EP)]).unwrap();
    s.retype(u, Kind::Reply, 0, &[root(REPLY)]).unwrap();
    s.retype(u, Kind::CNode, 0, &[root(HOME)]).unwrap();
    s.retype(u, Kind::Frame, 0, &[root(FRAME)]).unwrap();
    s.retype(u, Kind::PageTable, 0, &[root(TABLE)]).unwrap();
    s.map_table(root(TABLE), root(SPACE)).unwrap();
    let x = obj(&s, root(HOME));
    s.mint(
        root(EP),
        slot(x, VIA),
        Rights::WRITE.union(Rights::GRANT),
        1,
    )
    .unwrap();
    s.copy(root(FRAME), slot(x, GIFT), Rights::ALL).unwrap();
    s.map(slot(x, GIFT), root(SPACE), Access::Write, None)
        .unwrap();
    for (thread, time) in [(A, TIME_A), (B, TIME_B)] {
        s.set_space(root(thread), root(SPACE)).unwrap();
        s.bind_sched(root(thread), root(time)).unwrap();
        s.configure_sched(S::sched_control_slot(), root(time), true)
            .unwrap();
        s.resume(root(thread)).unwrap();
    }
    s.set_root(root(A), root(HOME), 0).unwrap();
    s.set_root(root(B), S::ROOT_CNODE_SLOT, 0).unwrap();
    s.check().unwrap();
    s
}

fn home(s: &S) -> ObjId {
    obj(s, root(HOME))
}

fn step<const K: usize>(m: &mut J<K>, step: JoinStep) -> JoinOutcome {
    m.step(step).unwrap()
}
fn call<const K: usize>(m: &mut J<K>, core: usize, call: Call) -> JoinOutcome {
    step(m, JoinStep::Call { core, call })
}
fn dispatch(core: usize, thread: u16) -> JoinStep {
    JoinStep::Dispatch {
        core,
        thread: root(thread),
    }
}

/// A's call, with the frame capability moved or with nothing.
fn calls(gift: Option<bool>) -> Call {
    Call::Call {
        via: own(VIA),
        item: gift.map(|moved| (own(GIFT), moved)),
        into: own(BACK),
        more: [None; 2],
        accept: columen_model::Accept::ANY,
        deadline: u64::MAX,
        budget: BIG,
    }
}
const RECV: Call = Call::Recv {
    at: own(EP),
    reply: own(REPLY),
    into: own(IN),
    more: [None; 2],
    accept: columen_model::Accept::ANY,
    deadline: u64::MAX,
    budget: BIG,
};
const ANSWER: Call = Call::Reply {
    long: false,
    reply: root(REPLY),
    item: None,
};
fn delete(slot: SlotRef, budget: u32) -> Call {
    Call::Delete { slot, budget }
}

/// The rules, written here and not taken from the model. Once no call
/// is waiting for other cores: whatever a core runs can run (so it is
/// not blocked), in the address space its thread holds a capability to.
/// Always: no thread waits without a root CNode and an address space,
/// and no two cores run one thread.
fn sound<const K: usize>(m: &J<K>, threads: &[ObjId]) -> Result<(), &'static str> {
    let s = m.caps();
    for t in threads.iter().copied() {
        if s.object_kind(t) != Some(Kind::Thread) || s.wait_of(t).is_none() {
            continue;
        }
        if s.thread_root(t).is_none() || s.thread_space(t).is_none() {
            return Err("a thread waits without a root or a space");
        }
        if (0..K).any(|k| !m.is_waiting(k) && m.running(k) == Some(t)) {
            return Err("a core that is not in the kernel runs a blocked thread");
        }
    }
    for k in 0..K {
        let Some(t) = m.running(k) else { continue };
        if (0..k).any(|j| m.running(j) == Some(t)) {
            return Err("two cores run one thread");
        }
    }
    if (0..K).any(|k| m.is_waiting(k)) {
        return Ok(());
    }
    let fine = (0..K).all(|k| {
        m.running(k).is_none_or(|t| {
            s.can_run(t) && s.thread_space(t).is_some() && s.thread_space(t) == m.root_of(k)
        })
    });
    if fine {
        Ok(())
    } else {
        Err("a core runs a thread that cannot run there")
    }
}

fn ids(s: &S) -> [ObjId; 2] {
    [obj(s, root(A)), obj(s, root(B))]
}

/// A thread that blocks leaves its core in the same step; the meeting
/// moves a mapped capability, so the receive waits for the other cores
/// like any removal; the answer wakes the caller, which runs again only
/// when a core picks it.
#[test]
fn a_thread_that_blocks_leaves_its_core_and_runs_again_when_dispatched() {
    let mut m = J::<3>::new(world(), JoinRules::SPEC);
    let [a, b] = ids(m.caps());
    let x = home(m.caps());
    let frame = obj(m.caps(), root(FRAME));
    step(&mut m, dispatch(0, A));
    step(&mut m, dispatch(1, B));
    // Core 2, running some thread of this address space, has used the
    // caller's mapping of the frame.
    let touch = JoinStep::Touch {
        core: 2,
        slot: slot(x, GIFT),
    };
    assert_eq!(step(&mut m, touch), JoinOutcome::Loaded);

    assert_eq!(call(&mut m, 0, calls(Some(true))), JoinOutcome::Done);
    m.check().unwrap();
    sound(&m, &[a, b]).unwrap();
    assert_eq!(m.running(0), None);
    assert!(matches!(m.caps().wait_of(a), Some(Wait::Calling { .. })));
    // Nothing is in flight, and nothing was unmapped yet.
    assert!(m.caps().cap(slot(x, GIFT)).unwrap().is_some());
    assert!(m.holds(2, frame, Access::Write));
    // It is not picked while it waits.
    assert_eq!(m.step(dispatch(0, A)), Err(JoinError::NotEnabled));

    // The meeting takes the mapping out with the capability: a record.
    assert_eq!(call(&mut m, 1, RECV), JoinOutcome::Waiting);
    m.check().unwrap();
    sound(&m, &[a, b]).unwrap();
    assert!(m.caps().cap(root(IN)).unwrap().is_some());
    assert!(m.caps().cap(slot(x, GIFT)).unwrap().is_none());
    assert_eq!(m.caps().mapping(root(IN)), Ok(None));
    assert!(matches!(m.caps().wait_of(a), Some(Wait::Answering { .. })));
    assert!(m.holds(2, frame, Access::Write));
    step(&mut m, JoinStep::Serve { core: 2 });
    step(&mut m, JoinStep::Serve { core: 0 });
    assert!(!m.holds(2, frame, Access::Write));
    assert_eq!(
        step(&mut m, JoinStep::Resume { core: 1 }),
        JoinOutcome::Done
    );
    assert_eq!(m.running(1), Some(b));
    assert_eq!(m.caps().answer(b), Some(Ok(1)));

    assert_eq!(call(&mut m, 1, ANSWER), JoinOutcome::Done);
    m.check().unwrap();
    assert_eq!(m.caps().wait_of(a), None);
    assert_eq!(m.caps().answer(a), Some(Ok(0)));
    // Woken is not running.
    assert_eq!((m.running(0), m.running(2)), (None, None));
    // Its floating-point registers are still on core 0: it starts
    // there, or elsewhere once they are saved.
    assert_eq!(m.step(dispatch(2, A)), Err(JoinError::NotEnabled));
    let mut there = m.clone();
    assert_eq!(step(&mut there, dispatch(0, A)), JoinOutcome::Stepped);
    there.check().unwrap();
    step(&mut m, JoinStep::SaveFpu { core: 0 });
    assert_eq!(step(&mut m, dispatch(2, A)), JoinOutcome::Stepped);
    m.check().unwrap();
    sound(&m, &[a, b]).unwrap();
}

/// The receiver first: it leaves its core, and the call that meets it
/// wakes it without any core being told.
#[test]
fn a_receiver_that_waits_is_woken_by_the_call_and_dispatched_later() {
    let mut m = J::<2>::new(world(), JoinRules::SPEC);
    let [a, b] = ids(m.caps());
    step(&mut m, dispatch(0, A));
    step(&mut m, dispatch(1, B));
    assert_eq!(call(&mut m, 1, RECV), JoinOutcome::Done);
    assert_eq!(m.running(1), None);
    assert!(matches!(m.caps().wait_of(b), Some(Wait::Receiving { .. })));
    m.check().unwrap();
    assert_eq!(call(&mut m, 0, calls(None)), JoinOutcome::Done);
    m.check().unwrap();
    sound(&m, &[a, b]).unwrap();
    // The caller is held by the Reply object and off its core; the
    // receiver can run and runs nowhere.
    assert_eq!((m.running(0), m.running(1)), (None, None));
    assert!(m.caps().can_run(b) && !m.caps().can_run(a));
    assert_eq!(step(&mut m, dispatch(1, B)), JoinOutcome::Stepped);
    assert_eq!(call(&mut m, 1, ANSWER), JoinOutcome::Done);
    assert_eq!(step(&mut m, dispatch(0, A)), JoinOutcome::Stepped);
    m.check().unwrap();
    sound(&m, &[a, b]).unwrap();
}

/// An error only when nothing has changed: a receive that only looks,
/// and sent away a caller it could not meet, is preempted and not
/// refused, and the caller stays sent away.
#[test]
fn a_receive_that_sent_callers_away_is_preempted_and_not_refused() {
    let mut m = J::<2>::new(world(), JoinRules::SPEC);
    let [a, b] = ids(m.caps());
    step(&mut m, dispatch(0, A));
    step(&mut m, dispatch(1, B));
    assert_eq!(call(&mut m, 0, calls(None)), JoinOutcome::Done);
    assert!(matches!(m.caps().wait_of(a), Some(Wait::Calling { .. })));
    // The capability the caller called through goes: it waits on, and
    // can be met no more.
    let via = slot(home(m.caps()), VIA);
    assert_eq!(call(&mut m, 1, delete(via, BIG)), JoinOutcome::Done);
    assert!(matches!(m.caps().wait_of(a), Some(Wait::Calling { .. })));
    let looks = Call::RecvUntil {
        at: own(EP),
        reply: own(REPLY),
        deadline: 0,
        budget: BIG,
    };
    assert_eq!(call(&mut m, 1, looks), JoinOutcome::Preempted);
    assert!(m.caps().wait_of(a).is_none() && m.caps().can_run(a));
    // Made again, it is refused with nothing changed.
    let before = m.caps().clone();
    assert_eq!(
        call(&mut m, 1, looks),
        JoinOutcome::Refused(Error::NotReady)
    );
    assert!(*m.caps() == before);
    assert!(matches!(m.caps().answer(a), Some(Err(_))));
    assert_eq!(m.running(1), Some(b));
    m.check().unwrap();
    sound(&m, &[a, b]).unwrap();
}

/// A thread that waits at a notification leaves its core in the same
/// step and no core is told anything. A signal from another core wakes
/// it and does not stop the signaller: woken, it runs when a core
/// picks it. With bits already there a wait takes them and the thread
/// stays on its core. Stopping a thread that waits there needs no
/// core either.
#[test]
fn a_thread_waits_at_a_notification_and_a_signal_from_another_core_wakes_it() {
    const NTFN: u16 = 14;
    const BELL: u16 = 5;
    let mut s = world();
    let x = home(&s);
    s.retype(S::BOOT_UNTYPED_SLOT, Kind::Notification, 0, &[root(NTFN)])
        .unwrap();
    s.mint(root(NTFN), slot(x, BELL), Rights::WRITE, 0x40)
        .unwrap();
    let n = obj(&s, root(NTFN));
    let mut m = J::<2>::new(s, JoinRules::SPEC);
    let [a, b] = ids(m.caps());
    let wait = Call::Wait { at: own(NTFN) };
    let signal = Call::Signal { via: slot(x, BELL) };
    step(&mut m, dispatch(0, A));
    step(&mut m, dispatch(1, B));

    assert_eq!(call(&mut m, 1, wait), JoinOutcome::Done);
    m.check().unwrap();
    sound(&m, &[a, b]).unwrap();
    assert_eq!((m.running(0), m.running(1)), (Some(a), None));
    assert!(matches!(m.caps().wait_of(b), Some(Wait::Notified { .. })));
    assert_eq!(m.caps().waiter_of(n), Some(b));
    assert_eq!(m.step(dispatch(1, B)), Err(JoinError::NotEnabled));

    assert_eq!(call(&mut m, 0, signal), JoinOutcome::Done);
    m.check().unwrap();
    sound(&m, &[a, b]).unwrap();
    // The signaller goes on; the woken thread runs nowhere yet.
    assert_eq!((m.running(0), m.running(1)), (Some(a), None));
    assert_eq!(m.caps().answer(b), Some(Ok(0x40)));
    assert_eq!((m.caps().waiter_of(n), m.caps().bits_of(n)), (None, 0));
    assert_eq!(step(&mut m, dispatch(1, B)), JoinOutcome::Stepped);

    // Bits first: the wait takes them and the thread stays.
    assert_eq!(call(&mut m, 0, signal), JoinOutcome::Done);
    assert_eq!(m.caps().bits_of(n), 0x40);
    assert_eq!(call(&mut m, 1, wait), JoinOutcome::Done);
    assert_eq!(m.running(1), Some(b));
    assert_eq!(m.caps().answer(b), Some(Ok(0x40)));
    m.check().unwrap();

    // It waits again, and is stopped from the other core: no record.
    assert_eq!(call(&mut m, 1, wait), JoinOutcome::Done);
    assert_eq!(
        call(&mut m, 0, Call::Suspend { thread: root(B) }),
        JoinOutcome::Done
    );
    assert_eq!(m.caps().waiter_of(n), None);
    assert_eq!(m.caps().answer(b), Some(Err(Error::Cancelled)));
    m.check().unwrap();
    sound(&m, &[a, b]).unwrap();
}

/// Only a thread calls or receives, and it names slots from its own
/// root: the server's addresses mean nothing to the caller.
#[test]
fn a_call_is_the_call_of_the_thread_the_core_runs() {
    let mut m = J::<2>::new(world(), JoinRules::SPEC);
    let before = m.clone();
    assert_eq!(
        call(&mut m, 0, calls(None)),
        JoinOutcome::Refused(Error::NotConfigured)
    );
    assert_eq!(
        call(&mut m, 0, RECV),
        JoinOutcome::Refused(Error::NotConfigured)
    );
    assert!(m == before);
    step(&mut m, dispatch(0, A));
    // Slot 7 of A's home is empty; slot 7 of the root task's CNode is
    // the endpoint.
    assert_eq!(
        call(&mut m, 0, RECV),
        JoinOutcome::Refused(Error::EmptySlot)
    );
    assert_eq!(m.running(0), Some(ids(m.caps())[0]));
}

/// Review of change set 48, point 4: a thread that is destroyed in
/// steps while another core runs it is named and held; a third core
/// that finishes the destruction does not free it and has nothing more
/// to tell the core that runs it (review finding C-K5b-4); it goes
/// when the record that names it is retired, which is after that core
/// has stopped.
#[test]
fn a_thread_destroyed_in_steps_stays_while_a_core_may_run_it() {
    let mut m = J::<3>::new(world(), JoinRules::SPEC);
    let [a, b] = ids(m.caps());
    let x = home(m.caps());
    assert_eq!(call(&mut m, 0, delete(root(HOME), BIG)), JoinOutcome::Done);
    assert_eq!(m.caps().caps_to(x), 1);
    step(&mut m, dispatch(1, A));
    m.check().unwrap();

    // The first step makes the thread a zombie: it can no longer run,
    // core 1 is told, and core 0 waits.
    assert_eq!(call(&mut m, 0, delete(root(A), 1)), JoinOutcome::Waiting);
    m.check().unwrap();
    sound(&m, &[a, b]).unwrap();
    assert_eq!(m.caps().is_zombie(root(A)), Ok(true));
    assert_eq!(m.running(1), Some(a));
    // Core 2 finishes the destruction meanwhile. Core 1 still runs the
    // thread and has been told to stop it by core 0's record, which
    // holds the thread: core 2 does not name it again. (It waits for
    // what it took away itself.)
    assert_eq!(call(&mut m, 2, delete(root(A), BIG)), JoinOutcome::Waiting);
    assert!(m.record_stops(0, a) && !m.record_stops(2, a));
    m.check().unwrap();
    assert_eq!(m.caps().cap(root(A)), Ok(None));
    assert_eq!(m.caps().object_kind(x), None);
    // No capability, no slot, and still there.
    assert_eq!(m.caps().caps_to(a), 0);
    assert_eq!(m.caps().object_kind(a), Some(Kind::Thread));

    step(&mut m, JoinStep::Serve { core: 1 });
    assert_eq!(m.running(1), None);
    // Cores that wait in the kernel answer each other, each before it
    // retires its own record (review finding C-K5-4).
    step(&mut m, JoinStep::Serve { core: 2 });
    assert_eq!(
        m.step(JoinStep::Resume { core: 0 }),
        Err(columen_model::JoinError::NotEnabled)
    );
    step(&mut m, JoinStep::Serve { core: 0 });
    assert_eq!(
        step(&mut m, JoinStep::Resume { core: 0 }),
        JoinOutcome::Preempted
    );
    m.check().unwrap();
    // The record that named it is retired, every core having answered.
    assert_eq!(m.caps().object_kind(a), None);
    assert_eq!(
        step(&mut m, JoinStep::Resume { core: 2 }),
        JoinOutcome::Done
    );
    m.check().unwrap();
    assert!(m.is_quiescent());
}

/// A waiting thread that is stopped from another core is on no core:
/// the call that stops it has nobody to wait for, once the core it
/// blocked on has saved its floating-point registers. Before that, a
/// call that destroys the thread waits for that core, as for any thread
/// that stopped running there.
#[test]
fn stopping_a_thread_that_waits_needs_no_core() {
    for stop in [
        Call::Suspend { thread: root(A) },
        delete(root(A), BIG),
        Call::Revoke {
            slot: root(HOME),
            budget: BIG,
        },
        Call::SetRoot {
            thread: root(A),
            cnode: S::ROOT_CNODE_SLOT,
            budget: BIG,
        },
    ] {
        let mut m = J::<2>::new(world(), JoinRules::SPEC);
        let [a, b] = ids(m.caps());
        let ep = obj(m.caps(), root(EP));
        step(&mut m, dispatch(0, A));
        assert_eq!(call(&mut m, 0, calls(None)), JoinOutcome::Done);
        assert_eq!(m.caps().waiters(ep), 1);
        let mut lazy = m.clone();
        let expected = if stop == delete(root(A), BIG) {
            JoinOutcome::Waiting
        } else {
            JoinOutcome::Done
        };
        assert_eq!(call(&mut lazy, 1, stop), expected, "{stop:?}");
        lazy.check().unwrap();
        assert_eq!(lazy.caps().waiters(ep), 0, "{stop:?}");
        step(&mut m, JoinStep::SaveFpu { core: 0 });
        assert_eq!(call(&mut m, 1, stop), JoinOutcome::Done, "{stop:?}");
        m.check().unwrap();
        sound(&m, &[a, b]).unwrap();
        assert_eq!(m.caps().waiters(ep), 0, "{stop:?}");
        assert!(!m.is_waiting(1));
    }
    // Taking its time away is not stopping its wait: it stays in the
    // queue, and is served, and runs when it has time again.
    let mut m = J::<2>::new(world(), JoinRules::SPEC);
    let ep = obj(m.caps(), root(EP));
    step(&mut m, dispatch(0, A));
    call(&mut m, 0, calls(None));
    assert_eq!(
        call(&mut m, 1, delete(root(TIME_A), BIG)),
        JoinOutcome::Done
    );
    assert_eq!(m.caps().waiters(ep), 1);
    m.check().unwrap();
}

fn steps() -> Vec<JoinStep> {
    let s = world();
    let x = home(&s);
    let calls = [
        calls(Some(true)),
        calls(None),
        RECV,
        ANSWER,
        Call::Reply {
            long: false,
            reply: root(REPLY),
            item: Some(root(IN)),
        },
        Call::SendNow {
            long: false,
            via: slot(x, VIA),
            budget: 1,
        },
        Call::Suspend { thread: root(A) },
        Call::ResumeThread { thread: root(A) },
        delete(root(A), 1),
        delete(root(HOME), BIG),
        delete(root(REPLY), BIG),
        delete(root(IN), BIG),
        Call::Revoke {
            slot: root(EP),
            budget: 1,
        },
        Call::Revoke {
            slot: root(FRAME),
            budget: BIG,
        },
        Call::Revoke {
            slot: S::BOOT_UNTYPED_SLOT,
            budget: 1,
        },
        Call::SetRoot {
            thread: root(A),
            cnode: S::ROOT_CNODE_SLOT,
            budget: 1,
        },
        Call::SetSpace {
            thread: root(B),
            space: root(SPACE),
        },
    ];
    let mut out = Vec::new();
    for core in 0..2 {
        out.extend(
            calls
                .iter()
                .map(|call| JoinStep::Call { core, call: *call }),
        );
        out.extend([
            dispatch(core, A),
            dispatch(core, B),
            JoinStep::Yield { core },
            JoinStep::SaveFpu { core },
            JoinStep::Touch {
                core,
                slot: slot(x, GIFT),
            },
            JoinStep::Touch {
                core,
                slot: root(IN),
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
    broken: Option<String>,
    /// A thread blocked and its core ran nothing after.
    left: usize,
    /// A meeting that had to wait for another core.
    waited: usize,
    /// A thread that had been woken was dispatched.
    woken: usize,
    /// A thread's wait was ended from outside.
    cancelled: usize,
    /// A thread with no capability left whose memory was still there.
    kept: usize,
    /// A send-away loop ran out of budget.
    preempted: usize,
    /// Steps taken while a revoke was part done, and those of them
    /// that were a round of that revoke.
    during: usize,
    rounds: usize,
    /// A step by anyone that left a revoke with more to do than before.
    grew: usize,
    /// A round of a revoke that left it with as much to do as before.
    idle: usize,
}

/// The slots revokes are made through here.
const REVOKED: [SlotRef; 3] = [root(EP), root(CROWD_EP), S::BOOT_UNTYPED_SLOT];

/// What a revoke in progress on `slot` still has to do: the rounds of
/// one step it takes to finish with nobody else doing anything. Counted
/// by doing them on a copy, so it is the work itself and not an
/// estimate of it.
fn left_to_do(s: &S, slot: SlotRef) -> Option<usize> {
    if s.is_revoking(slot) != Ok(true) {
        return None;
    }
    let mut copy = s.clone();
    for rounds in 1..10_000 {
        match copy.revoke(slot, 1) {
            Ok(Progress::Done) => return Some(rounds),
            Ok(Progress::Preempted) => {}
            // The slot went with what the revoke destroyed.
            Err(_) => return Some(rounds),
        }
    }
    panic!("a revoke that never ends");
}

/// Three starts: nothing running, the caller waiting in its call, the
/// server waiting in its receive.
fn starts(rules: JoinRules) -> Vec<J<2>> {
    let fresh = J::<2>::new(world(), rules);
    let mut calling = fresh.clone();
    step(&mut calling, dispatch(0, A));
    call(&mut calling, 0, calls(Some(true)));
    let mut receiving = fresh.clone();
    step(&mut receiving, dispatch(1, B));
    call(&mut receiving, 1, RECV);
    step(&mut receiving, dispatch(0, A));
    vec![fresh, calling, receiving]
}

fn explore(rules: JoinRules, depth: usize) -> Seen {
    let ep = obj(&world(), root(EP));
    explore_from(rules, starts(rules), &steps(), (&ids(&world()), ep), depth)
}

fn explore_from(
    rules: JoinRules,
    mut level: Vec<J<2>>,
    steps: &[JoinStep],
    world: (&[ObjId], ObjId),
    depth: usize,
) -> Seen {
    let hash = |m: &J<2>| {
        let mut h = DefaultHasher::new();
        m.hash(&mut h);
        h.finish()
    };
    let (threads, ep) = world;
    let mut seen = Seen::default();
    let mut visited = HashSet::new();
    for round in 0..depth {
        let mut next = Vec::new();
        for state in &level {
            for step in steps {
                let mut m = state.clone();
                let outcome = match m.step(*step) {
                    Ok(o) => o,
                    Err(JoinError::NotEnabled) => {
                        assert!(&m == state, "{step:?} not enabled and changed something");
                        continue;
                    }
                    Err(e) => panic!("{step:?}: {e:?}"),
                };
                let broken = m
                    .check()
                    .map_err(|b: JoinBroken| format!("{b:?}"))
                    .and_then(|()| sound(&m, threads).map_err(str::to_owned));
                if let Err(b) = broken {
                    if seen.broken.is_none() && rules == JoinRules::SPEC {
                        eprintln!("{b} after {step:?} -> {outcome:?}");
                    }
                    seen.broken.get_or_insert(b);
                    continue;
                }
                let (was, now) = (state.caps(), m.caps());
                if let JoinStep::Call { core, call } = *step {
                    let blocks = matches!(call, Call::Call { .. } | Call::Recv { .. });
                    let ran = state.running(core);
                    if blocks && ran.is_some_and(|t| now.wait_of(t).is_some()) {
                        assert_eq!(m.running(core), None, "{step:?}");
                        seen.left += 1;
                    }
                    if blocks && outcome == JoinOutcome::Waiting {
                        seen.waited += 1;
                    }
                    // A refused call changed nothing.
                    if matches!(outcome, JoinOutcome::Refused(_)) {
                        assert!(now == was, "{step:?} refused and changed something");
                    }
                    // A loop that sends waiters away and runs out of
                    // budget has sent one away for each unit.
                    let budget = match call {
                        Call::SendNow { budget, .. }
                        | Call::Call { budget, .. }
                        | Call::Recv { budget, .. } => Some(budget),
                        _ => None,
                    };
                    if let (Some(budget), JoinOutcome::Preempted) = (budget, outcome) {
                        if budget == 0 {
                            assert!(now == was, "{step:?} without budget changed something");
                        } else {
                            assert!(now.waiters(ep) < was.waiters(ep), "{step:?}");
                            seen.preempted += 1;
                        }
                    }
                }
                for through in REVOKED {
                    let (Some(before), Some(after)) =
                        (left_to_do(was, through), left_to_do(now, through))
                    else {
                        continue;
                    };
                    seen.during += 1;
                    let own = matches!(
                        *step,
                        JoinStep::Call { call: Call::Revoke { slot, .. }, .. } if slot == through
                    );
                    if after > before {
                        if seen.grew == 0 {
                            eprintln!(
                                "grew {before} -> {after} through {through:?} after {step:?} -> {outcome:?}"
                            );
                        }
                        seen.grew += 1;
                    }
                    let ran = matches!(
                        outcome,
                        JoinOutcome::Done | JoinOutcome::Preempted | JoinOutcome::Waiting
                    );
                    if own && ran {
                        seen.rounds += 1;
                        if after >= before {
                            if seen.idle == 0 {
                                eprintln!(
                                    "idle {before} -> {after} through {through:?} after {step:?} -> {outcome:?}"
                                );
                            }
                            seen.idle += 1;
                        }
                    }
                }
                for t in threads.iter().copied() {
                    let ended =
                        was.wait_of(t).is_some() && now.answer(t) == Some(Err(Error::Cancelled));
                    if ended {
                        seen.cancelled += 1;
                    }
                    if now.caps_to(t) == 0 && now.object_kind(t) == Some(Kind::Thread) {
                        seen.kept += 1;
                    }
                    let picked = matches!(step, JoinStep::Dispatch { .. })
                        && (0..2).any(|k| m.running(k) == Some(t) && state.running(k).is_none());
                    if picked && matches!(was.answer(t), Some(Ok(_))) {
                        seen.woken += 1;
                    }
                }
                if visited.insert(hash(&m)) {
                    seen.states += 1;
                    if round + 1 < depth {
                        next.push(m);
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
fn every_short_interleaving_of_calls_and_receives_keeps_every_invariant() {
    let depth = if std::env::var("COLUMEN_FUZZ_STEPS").is_ok() {
        6
    } else {
        5
    };
    let seen = explore(JoinRules::SPEC, depth);
    assert_eq!(seen.broken, None);
    assert!(
        seen.left > 0 && seen.waited > 0 && seen.woken > 0 && seen.cancelled > 0,
        "{seen:?}"
    );
    // While a revoke is part done, no step of anyone leaves it more to
    // do, and each of its own rounds leaves it less.
    assert!(seen.during > 1000 && seen.rounds > 100, "{seen:?}");
    assert_eq!((seen.grew, seen.idle), (0, 0));
}

/// The rules that waiting leans on, each switched off, are missed.
#[test]
fn each_rule_off_is_found_with_waiting_threads() {
    let off = [
        JoinRules {
            shoot_down: false,
            ..JoinRules::SPEC
        },
        JoinRules {
            stop_threads: false,
            ..JoinRules::SPEC
        },
    ];
    for rules in off {
        let seen = explore(rules, 4);
        assert!(seen.broken.is_some(), "{rules:?} {seen:?}");
    }
    // A thread that is held while it is destroyed in steps: without the
    // hold, core 1 runs a thread whose memory is gone.
    let rules = JoinRules {
        hold_threads: false,
        ..JoinRules::SPEC
    };
    let mut m = J::<3>::new(world(), rules);
    call(&mut m, 0, delete(root(HOME), BIG));
    step(&mut m, dispatch(1, A));
    call(&mut m, 0, delete(root(A), 1));
    call(&mut m, 2, delete(root(A), BIG));
    assert_eq!(m.check(), Err(JoinBroken::FreedThread));
}

// A second world for the loops that send waiters away: four threads
// with the root task's CNode as their root, two Reply objects, and an
// endpoint capability of its own for each thread, which can be taken.
const C: u16 = 4;
const D: u16 = 5;
const TIMES: [u16; 4] = [6, 7, 8, 9];
const CROWD_SPACE: u16 = 10;
const CROWD_EP: u16 = 11;
const REPLIES: [u16; 2] = [12, 13];
const VIAS: [u16; 2] = [14, 15];
const ATS: [u16; 2] = [16, 17];
const INTO: [u16; 2] = [18, 19];
const CROWD_TABLE: u16 = 21;

fn crowd() -> S {
    let mut s = S::boot_with_sched(18).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    let threads = [A, B, C, D];
    s.retype(u, Kind::Thread, 0, &threads.map(root)).unwrap();
    s.retype(u, Kind::SchedContext, 0, &TIMES.map(root))
        .unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(CROWD_SPACE)])
        .unwrap();
    // Nothing runs in an address space with no top table.
    s.retype(u, Kind::PageTable, 0, &[root(CROWD_TABLE)])
        .unwrap();
    s.map_table(root(CROWD_TABLE), root(CROWD_SPACE)).unwrap();
    s.retype(u, Kind::Endpoint, 0, &[root(CROWD_EP)]).unwrap();
    s.retype(u, Kind::Reply, 0, &REPLIES.map(root)).unwrap();
    for (thread, time) in threads.into_iter().zip(TIMES) {
        s.set_space(root(thread), root(CROWD_SPACE)).unwrap();
        s.bind_sched(root(thread), root(time)).unwrap();
        s.configure_sched(S::sched_control_slot(), root(time), true)
            .unwrap();
        s.resume(root(thread)).unwrap();
        s.set_root(root(thread), S::ROOT_CNODE_SLOT, 0).unwrap();
    }
    for slot in VIAS.into_iter().chain(ATS) {
        s.copy(root(CROWD_EP), root(slot), Rights::ALL).unwrap();
    }
    s.check().unwrap();
    s
}

fn crowd_call(n: usize, budget: u32) -> Call {
    Call::Call {
        via: own(VIAS[n]),
        item: None,
        into: own(INTO[n]),
        more: [None; 2],
        accept: columen_model::Accept::ANY,
        deadline: u64::MAX,
        budget,
    }
}
fn crowd_recv(n: usize, budget: u32) -> Call {
    Call::Recv {
        at: own(ATS[n]),
        reply: own(REPLIES[n]),
        into: own(INTO[n]),
        more: [None; 2],
        accept: columen_model::Accept::ANY,
        deadline: u64::MAX,
        budget,
    }
}

/// Two receivers wait and lose their endpoint capabilities; or two
/// callers queue and lose theirs.
fn crowd_starts() -> [J<2>; 2] {
    let mut receivers = J::<2>::new(crowd(), JoinRules::SPEC);
    let mut callers = receivers.clone();
    for (n, thread) in [C, D].into_iter().enumerate() {
        step(&mut receivers, dispatch(1, thread));
        assert_eq!(
            call(&mut receivers, 1, crowd_recv(n, BIG)),
            JoinOutcome::Done
        );
        step(&mut receivers, JoinStep::SaveFpu { core: 1 });
    }
    for (n, thread) in [A, B].into_iter().enumerate() {
        step(&mut callers, dispatch(0, thread));
        assert_eq!(call(&mut callers, 0, crowd_call(n, BIG)), JoinOutcome::Done);
        step(&mut callers, JoinStep::SaveFpu { core: 0 });
    }
    for slot in ATS {
        assert_eq!(
            call(&mut receivers, 0, delete(root(slot), BIG)),
            JoinOutcome::Done
        );
    }
    for slot in VIAS {
        assert_eq!(
            call(&mut callers, 0, delete(root(slot), BIG)),
            JoinOutcome::Done
        );
    }
    receivers.check().unwrap();
    callers.check().unwrap();
    [receivers, callers]
}

/// Review finding C49-1: the loops that send away waiters nobody can
/// serve, with too small a budget, among cores. Each unit of budget
/// sends one away; a call without budget changes nothing; the caller
/// that was preempted stays on its core and makes the call again.
#[test]
fn sending_waiters_away_takes_a_round_for_each_among_cores() {
    let [receivers, callers] = crowd_starts();
    let ep = obj(receivers.caps(), root(CROWD_EP));
    let [a, _, c, _] = [A, B, C, D].map(|t| obj(receivers.caps(), root(t)));

    // A caller meets two receivers that can no longer be served.
    let mut m = receivers.clone();
    step(&mut m, dispatch(0, A));
    let before = m.clone();
    assert_eq!(call(&mut m, 0, crowd_call(0, 0)), JoinOutcome::Preempted);
    assert!(m == before);
    assert_eq!(call(&mut m, 0, crowd_call(0, 1)), JoinOutcome::Preempted);
    assert_eq!(m.caps().waiters(ep), 1);
    assert_eq!(m.running(0), Some(a));
    m.check().unwrap();
    // The next round sends the last one away and goes on to wait.
    assert_eq!(call(&mut m, 0, crowd_call(0, 1)), JoinOutcome::Done);
    assert!(matches!(m.caps().wait_of(a), Some(Wait::Calling { .. })));
    assert_eq!(m.running(0), None);
    m.check().unwrap();

    // The same for a send, which then finds nobody.
    let mut m = receivers.clone();
    let send = Call::SendNow {
        long: false,
        via: root(CROWD_EP),
        budget: 1,
    };
    // The round that sends the last one away says so, since an error
    // may change nothing; the send after it gets the error.
    for left in [1, 0] {
        assert_eq!(call(&mut m, 0, send), JoinOutcome::Preempted);
        assert_eq!(m.caps().waiters(ep), left);
    }
    assert_eq!(call(&mut m, 0, send), JoinOutcome::Refused(Error::NotReady));
    m.check().unwrap();

    // A receiver meets two callers that can no longer be served.
    let mut m = callers.clone();
    step(&mut m, dispatch(1, C));
    let before = m.clone();
    assert_eq!(call(&mut m, 1, crowd_recv(0, 0)), JoinOutcome::Preempted);
    assert!(m == before);
    assert_eq!(call(&mut m, 1, crowd_recv(0, 1)), JoinOutcome::Preempted);
    assert_eq!(m.caps().waiters(ep), 1);
    assert_eq!(m.running(1), Some(c));
    m.check().unwrap();
    assert_eq!(call(&mut m, 1, crowd_recv(0, 1)), JoinOutcome::Done);
    assert!(matches!(m.caps().wait_of(c), Some(Wait::Receiving { .. })));
    // The callers sent away can run again, each with its error.
    assert_eq!(m.caps().answer(a), Some(Err(Error::EmptySlot)));
    assert!(m.caps().can_run(a));
    m.check().unwrap();
}

/// And every interleaving of four steps from those two states, with
/// budgets of none and one, the other threads coming and going.
#[test]
fn every_short_interleaving_of_the_send_away_loops_keeps_every_invariant() {
    let s = crowd();
    let threads = [A, B, C, D].map(|t| obj(&s, root(t)));
    let ep = obj(&s, root(CROWD_EP));
    let mut calls = vec![
        Call::SendNow {
            long: false,
            via: root(CROWD_EP),
            budget: 1,
        },
        Call::Reply {
            long: false,
            reply: root(REPLIES[0]),
            item: None,
        },
        Call::Suspend { thread: root(D) },
        delete(root(CROWD_EP), 1),
        Call::Revoke {
            slot: root(CROWD_EP),
            budget: 1,
        },
    ];
    for n in 0..2 {
        for budget in [0, 1] {
            calls.extend([crowd_call(n, budget), crowd_recv(n, budget)]);
        }
    }
    let mut steps = Vec::new();
    for core in 0..2 {
        steps.extend(
            calls
                .iter()
                .map(|call| JoinStep::Call { core, call: *call }),
        );
        steps.extend([A, B, C, D].map(|t| dispatch(core, t)));
        steps.extend([
            JoinStep::Yield { core },
            JoinStep::SaveFpu { core },
            JoinStep::Serve { core },
            JoinStep::Resume { core },
        ]);
    }
    let depth = if std::env::var("COLUMEN_FUZZ_STEPS").is_ok() {
        5
    } else {
        4
    };
    let seen = explore_from(
        JoinRules::SPEC,
        crowd_starts().to_vec(),
        &steps,
        (&threads, ep),
        depth,
    );
    assert_eq!(seen.broken, None);
    assert!(seen.preempted > 0 && seen.left > 0, "{seen:?}");
    assert_eq!((seen.grew, seen.idle), (0, 0));
}
