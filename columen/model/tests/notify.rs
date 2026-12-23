//! Notifications: `Signal`, `Wait` and what ends a wait (kernel spec
//! §6.3).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{
    Error, Kind, ObjId, Progress, Rights, Signalled, SlotAddr, SlotRef, State, Wait, Waited,
};

const CN: usize = 16;
type S = State<28, CN>;

fn slot(cnode: ObjId, index: u16) -> SlotRef {
    SlotRef { cnode, index }
}
fn root(index: u16) -> SlotRef {
    slot(S::ROOT_CNODE, index)
}
const U: SlotRef = S::BOOT_UNTYPED_SLOT;
// Three threads; their address space; untyped memory with the
// notification made from it; a CNode for the rest.
const A: u16 = 2;
const B: u16 = 3;
const C: u16 = 4;
const SPACE: u16 = 5;
const MEMORY: u16 = 6;
const NTFN: u16 = 7;
const BOX: u16 = 8;
const ENDPOINT: u16 = 9;
const FREE: u16 = 10;
// In the box: three SchedContexts, then capabilities to the
// notification: to signal bits 2 and 8, to signal with no badge, and
// two to wait with.
const BIT_2: u16 = 3;
const BIT_8: u16 = 4;
const PLAIN: u16 = 5;
const WAIT_A: u16 = 6;
const WAIT_B: u16 = 7;
const SPARE: u16 = 8;

struct W {
    s: S,
    bx: ObjId,
    a: ObjId,
    b: ObjId,
    c: ObjId,
    n: ObjId,
}

impl W {
    fn at(&self, index: u16) -> SlotRef {
        slot(self.bx, index)
    }
    fn threads(&self) -> [ObjId; 3] {
        [self.a, self.b, self.c]
    }
}

fn world() -> W {
    let mut s = S::boot_with_sched(24).unwrap();
    let obj = |s: &S, r: SlotRef| s.cap(r).unwrap().unwrap().obj;
    s.retype(U, Kind::Thread, 0, &[root(A), root(B), root(C)])
        .unwrap();
    s.retype(U, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    s.retype(U, Kind::CNode, 0, &[root(BOX)]).unwrap();
    s.retype(U, Kind::Untyped, 12, &[root(MEMORY)]).unwrap();
    s.retype(root(MEMORY), Kind::Notification, 0, &[root(NTFN)])
        .unwrap();
    s.retype(root(MEMORY), Kind::Endpoint, 0, &[root(ENDPOINT)])
        .unwrap();
    let bx = obj(&s, root(BOX));
    let times = [0, 1, 2].map(|i| slot(bx, i));
    s.retype(U, Kind::SchedContext, 0, &times).unwrap();
    for (thread, time) in [A, B, C].into_iter().zip(times) {
        s.set_space(root(thread), root(SPACE)).unwrap();
        s.bind_sched(root(thread), time).unwrap();
        s.configure_sched(S::sched_control_slot(), time, true)
            .unwrap();
        s.resume(root(thread)).unwrap();
    }
    s.mint(root(NTFN), slot(bx, BIT_2), Rights::WRITE, 1 << 2)
        .unwrap();
    s.mint(root(NTFN), slot(bx, BIT_8), Rights::WRITE, 1 << 8)
        .unwrap();
    s.copy(root(NTFN), slot(bx, PLAIN), Rights::WRITE).unwrap();
    s.copy(root(NTFN), slot(bx, WAIT_A), Rights::READ).unwrap();
    s.copy(root(NTFN), slot(bx, WAIT_B), Rights::READ).unwrap();
    s.check().unwrap();
    W {
        a: obj(&s, root(A)),
        b: obj(&s, root(B)),
        c: obj(&s, root(C)),
        n: obj(&s, root(NTFN)),
        bx,
        s,
    }
}

/// Bits signalled with nobody waiting stay in the word, each
/// capability adding its badge and one with no badge bit 0. A wait
/// takes the whole word and leaves nought, so nothing is shown twice
/// and the next wait waits.
#[test]
fn bits_are_kept_until_a_wait_takes_the_whole_word() {
    let mut w = world();
    assert_eq!(w.s.signal(w.at(BIT_2)), Ok(Signalled::Kept));
    assert_eq!(w.s.signal(w.at(BIT_8)), Ok(Signalled::Kept));
    assert_eq!(w.s.signal(w.at(BIT_2)), Ok(Signalled::Kept));
    assert_eq!(w.s.bits_of(w.n), 0x104);
    assert_eq!(w.s.signal(w.at(PLAIN)), Ok(Signalled::Kept));
    assert_eq!(w.s.bits_of(w.n), 0x105);
    w.s.check().unwrap();

    assert_eq!(w.s.wait_on(w.a, w.at(WAIT_A)), Ok(Waited::Had(0x105)));
    assert_eq!(w.s.answer(w.a), Some(Ok(0x105)));
    assert_eq!(w.s.wait_of(w.a), None);
    assert_eq!((w.s.bits_of(w.n), w.s.waiter_of(w.n)), (0, None));
    w.s.check().unwrap();

    assert_eq!(w.s.wait_on(w.a, w.at(WAIT_A)), Ok(Waited::Waits));
    assert!(matches!(w.s.wait_of(w.a), Some(Wait::Notified { .. })));
    assert_eq!(w.s.answer(w.a), None);
    assert_eq!(w.s.waiter_of(w.n), Some(w.a));
    w.s.check().unwrap();
}

/// A signal wakes the thread that waits with the bits, and touches no
/// other thread: one step, whoever else there is.
#[test]
fn a_signal_wakes_the_one_waiter_and_touches_no_other_thread() {
    let mut w = world();
    assert_eq!(w.s.wait_on(w.b, w.at(WAIT_B)), Ok(Waited::Waits));
    let before = w.threads().map(|t| (w.s.wait_of(t), w.s.answer(t)));
    assert_eq!(w.s.signal(w.at(BIT_8)), Ok(Signalled::Woke(w.b)));
    let after = w.threads().map(|t| (w.s.wait_of(t), w.s.answer(t)));
    let changed = before.iter().zip(&after).filter(|(b, a)| b != a).count();
    assert_eq!(changed, 1);
    assert_eq!(w.s.answer(w.b), Some(Ok(1 << 8)));
    assert_eq!(w.s.wait_of(w.b), None);
    assert!(w.s.can_run(w.b));
    assert_eq!((w.s.bits_of(w.n), w.s.waiter_of(w.n)), (0, None));
    w.s.check().unwrap();
    // The next signal finds nobody and keeps its bits.
    assert_eq!(w.s.signal(w.at(BIT_2)), Ok(Signalled::Kept));
    assert_eq!(w.s.bits_of(w.n), 1 << 2);
}

/// One thread waits at a notification. A second is refused for as long
/// as the first can still be served, and that is no state to try
/// again in. A first that lost its capability does not keep the place:
/// the second sends it away with its error and waits (review finding
/// C-N-1).
#[test]
fn one_thread_waits_and_one_that_lost_its_capability_does_not_keep_the_place() {
    let mut w = world();
    assert_eq!(w.s.wait_on(w.a, w.at(WAIT_A)), Ok(Waited::Waits));
    let before = w.s.clone();
    assert_eq!(w.s.wait_on(w.b, w.at(WAIT_B)), Err(Error::AlreadyBound));
    assert!(w.s == before);

    // The first thread's capability goes.
    assert_eq!(w.s.delete(w.at(WAIT_A), 1), Ok(Progress::Done));
    w.s.check().unwrap();
    // It still waits: nobody has looked.
    assert_eq!(w.s.waiter_of(w.n), Some(w.a));
    assert_eq!(w.s.wait_on(w.b, w.at(WAIT_B)), Ok(Waited::Waits));
    assert_eq!(w.s.waiter_of(w.n), Some(w.b));
    assert_eq!(w.s.wait_of(w.a), None);
    assert_eq!(w.s.answer(w.a), Some(Err(Error::EmptySlot)));
    assert!(w.s.can_run(w.a));
    w.s.check().unwrap();
    // And the signal is the second's.
    assert_eq!(w.s.signal(w.at(BIT_2)), Ok(Signalled::Woke(w.b)));
    assert_eq!(w.s.answer(w.b), Some(Ok(1 << 2)));
}

/// The waiter is judged when the signal comes, as a receiver is at a
/// meeting: its capability must still be there, name the notification
/// and carry the read right. One that fails gets its error and none
/// of the bits, which stay for whoever waits next.
#[test]
fn a_waiter_whose_capability_went_gets_its_error_and_no_bits() {
    // The capability deleted; another put in its slot; the read right
    // not there.
    for case in 0..3 {
        let mut w = world();
        assert_eq!(w.s.wait_on(w.a, w.at(WAIT_A)), Ok(Waited::Waits));
        assert_eq!(w.s.delete(w.at(WAIT_A), 1), Ok(Progress::Done));
        let why = match case {
            0 => Error::EmptySlot,
            1 => {
                w.s.copy(root(ENDPOINT), w.at(WAIT_A), Rights::READ)
                    .unwrap();
                Error::WrongKind
            }
            _ => {
                w.s.copy(root(NTFN), w.at(WAIT_A), Rights::WRITE).unwrap();
                Error::NoRights
            }
        };
        w.s.check().unwrap();
        assert_eq!(w.s.signal(w.at(BIT_8)), Ok(Signalled::SentAway(w.a)));
        assert_eq!(w.s.answer(w.a), Some(Err(why)), "case {case}");
        assert_eq!(w.s.wait_of(w.a), None);
        assert_eq!((w.s.bits_of(w.n), w.s.waiter_of(w.n)), (1 << 8, None));
        w.s.check().unwrap();
        assert_eq!(w.s.wait_on(w.b, w.at(WAIT_B)), Ok(Waited::Had(1 << 8)));
    }
}

/// A wait is checked before it waits, and a refused signal or wait
/// changes nothing: the kinds, the rights (to signal is to write, to
/// wait is to read), a thread that cannot run, and a look that does
/// not wait.
#[test]
fn a_signal_needs_the_write_right_and_a_wait_the_read_right() {
    let mut w = world();
    let before = w.s.clone();
    assert_eq!(w.s.signal(w.at(WAIT_A)), Err(Error::NoRights));
    assert_eq!(w.s.signal(root(ENDPOINT)), Err(Error::WrongKind));
    assert_eq!(w.s.signal(w.at(SPARE)), Err(Error::EmptySlot));
    assert_eq!(w.s.wait_on(w.a, w.at(BIT_2)), Err(Error::NoRights));
    assert_eq!(w.s.wait_on(w.a, root(ENDPOINT)), Err(Error::WrongKind));
    assert_eq!(w.s.wait_on(w.a, w.at(SPARE)), Err(Error::EmptySlot));
    // By address from the thread's root CNode: it has none.
    let named = SlotAddr {
        via: None,
        index: NTFN,
    };
    assert_eq!(w.s.wait_at(w.a, named), Err(Error::NotConfigured));
    assert_eq!(w.s.poll_at(w.a, named), Err(Error::NotConfigured));
    w.s.suspend(root(C)).unwrap();
    let stopped = w.s.clone();
    assert_eq!(w.s.wait_on(w.c, w.at(WAIT_A)), Err(Error::NotConfigured));
    assert!(w.s == stopped);
    w.s.resume(root(C)).unwrap();
    assert!(w.s == before);

    // With a root CNode, by address: a look that does not wait.
    assert_eq!(w.s.set_root(root(A), root(BOX), 1), Ok(Progress::Done));
    let named = SlotAddr {
        via: None,
        index: WAIT_A,
    };
    assert_eq!(w.s.poll_at(w.a, named), Err(Error::NotReady));
    assert_eq!(w.s.wait_of(w.a), None);
    w.s.signal(w.at(PLAIN)).unwrap();
    assert_eq!(w.s.poll_at(w.a, named), Ok(1));
    assert_eq!(w.s.wait_at(w.a, named), Ok(Waited::Waits));
    assert_eq!(w.s.signal(w.at(BIT_2)), Ok(Signalled::Woke(w.a)));
    w.s.check().unwrap();
}

/// Every wait ends in one step for whoever ends it. A thread that is
/// suspended or destroyed, or given another address space, waits
/// nowhere and the place is free. A notification whose last capability
/// goes lets its waiter go, and bits nobody took go with it: no step
/// is left over, so it is never a zombie.
#[test]
fn what_ends_a_wait_ends_it_in_one_step() {
    for how in 0..3 {
        let mut w = world();
        assert_eq!(w.s.wait_on(w.a, w.at(WAIT_A)), Ok(Waited::Waits));
        match how {
            0 => w.s.suspend(root(A)).unwrap(),
            1 => assert_eq!(w.s.delete(root(A), 1), Ok(Progress::Done)),
            _ => {
                w.s.retype(U, Kind::AddressSpace, 0, &[root(FREE)]).unwrap();
                w.s.set_space(root(A), root(FREE)).unwrap();
            }
        }
        w.s.check().unwrap();
        assert_eq!(w.s.waiter_of(w.n), None, "how {how}");
        assert_eq!(w.s.wait_of(w.a), None);
        if how != 1 {
            assert_eq!(w.s.answer(w.a), Some(Err(Error::Cancelled)));
        }
        // The place is free, and a signal finds nobody.
        assert_eq!(w.s.signal(w.at(BIT_2)), Ok(Signalled::Kept));
        assert_eq!(w.s.wait_on(w.b, w.at(WAIT_B)), Ok(Waited::Had(1 << 2)));
        assert_eq!(w.s.wait_on(w.b, w.at(WAIT_B)), Ok(Waited::Waits));
        w.s.check().unwrap();
    }

    // The notification goes: with a waiter, and with bits.
    for waiting in [true, false] {
        let mut w = world();
        if waiting {
            assert_eq!(w.s.wait_on(w.a, w.at(WAIT_A)), Ok(Waited::Waits));
        } else {
            w.s.signal(w.at(BIT_8)).unwrap();
        }
        // Its memory is taken back: every capability to it goes, in
        // steps of one, and none of them is left as a zombie.
        let mut steps = 0;
        while w.s.revoke(root(MEMORY), 1).unwrap() != Progress::Done {
            steps += 1;
            assert!(steps < 64);
            w.s.check().unwrap();
        }
        w.s.check().unwrap();
        assert_eq!(w.s.cap(root(NTFN)).unwrap(), None);
        assert_eq!(w.s.bits_of(w.n), 0);
        assert_eq!(w.s.wait_of(w.a), None);
        if waiting {
            assert_eq!(w.s.answer(w.a), Some(Err(Error::PeerGone)));
            assert!(w.s.can_run(w.a));
        }
    }
}

/// Nobody begins to wait at a notification whose memory is being taken
/// back: from the first step of the revoke to the one that takes the
/// thread's capability.
#[test]
fn nobody_begins_to_wait_at_memory_being_taken_back() {
    let mut w = world();
    let mut refused = 0;
    for _ in 0..64 {
        let done = w.s.revoke(root(MEMORY), 1).unwrap() == Progress::Done;
        w.s.check().unwrap();
        if w.s.cap(w.at(WAIT_A)).unwrap().is_some() {
            let before = w.s.clone();
            assert_eq!(w.s.wait_on(w.a, w.at(WAIT_A)), Err(Error::RevokeInProgress));
            assert!(w.s == before);
            refused += 1;
        }
        if done {
            assert_eq!(w.s.cap(w.at(WAIT_A)).unwrap(), None);
            assert!(refused > 0);
            return;
        }
    }
    panic!("the revoke did not end");
}

/// Signals, waits, and everything that can end a wait or take a
/// capability, at random: the invariants hold after every step, a
/// refused call changes nothing, no signal touches more than one
/// thread, and no bit is lost or shown twice.
#[test]
fn a_random_walk_keeps_the_notification_invariants() {
    let steps: usize = std::env::var("COLUMEN_FUZZ_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let mut w = world();
    let fresh = w.s.clone();
    let (mut ok, mut refused, mut woke, mut away, mut had, mut bound) = (0, 0, 0, 0, 0, 0);
    for step in 0..steps {
        if next(300) == 0 {
            w.s = fresh.clone();
        }
        let who = w.threads()[usize::try_from(next(3)).unwrap()];
        let thread = [A, B, C][usize::try_from(next(3)).unwrap()];
        let any = [BIT_2, BIT_8, PLAIN, WAIT_A, WAIT_B, SPARE][usize::try_from(next(6)).unwrap()];
        let before = w.s.clone();
        let threads = w.threads();
        let waits = move |s: &S| threads.map(|t| (s.wait_of(t), s.answer(t)));
        let r = match next(12) {
            0..=2 => {
                let bits = w.s.cap(w.at(any)).unwrap().map_or(0, |c| c.badge.max(1));
                let held = w.s.bits_of(w.n);
                w.s.signal(w.at(any)).map(|how| {
                    let changed = waits(&before)
                        .iter()
                        .zip(&waits(&w.s))
                        .filter(|(b, a)| b != a)
                        .count();
                    match how {
                        Signalled::Kept => {
                            assert_eq!(changed, 0);
                            assert_eq!(w.s.bits_of(w.n), held | bits);
                        }
                        Signalled::Woke(t) => {
                            woke += 1;
                            assert_eq!(changed, 1);
                            assert_eq!(held, 0);
                            assert_eq!(w.s.answer(t), Some(Ok(bits)));
                            assert_eq!(w.s.bits_of(w.n), 0);
                        }
                        Signalled::SentAway(t) => {
                            away += 1;
                            assert_eq!(changed, 1);
                            assert!(matches!(w.s.answer(t), Some(Err(_))));
                            assert_eq!(w.s.bits_of(w.n), held | bits);
                        }
                    }
                })
            }
            3..=5 => {
                let held = w.s.bits_of(w.n);
                let r = w.s.wait_on(who, w.at(any));
                bound += usize::from(r == Err(Error::AlreadyBound));
                r.map(|how| match how {
                    Waited::Had(word) => {
                        had += 1;
                        assert!(word != 0 && word == held);
                        assert_eq!(w.s.bits_of(w.n), 0);
                    }
                    Waited::Waits => {
                        assert_eq!(held, 0);
                        assert_eq!(w.s.waiter_of(w.n), Some(who));
                    }
                })
            }
            6 => w.s.suspend(root(thread)),
            7 => w.s.resume(root(thread)),
            8 => w.s.delete(w.at(any), 1).map(|_| ()),
            9 => {
                let rights = [Rights::READ, Rights::WRITE][usize::try_from(next(2)).unwrap()];
                let from = [root(NTFN), root(ENDPOINT)][usize::try_from(next(5) / 4).unwrap()];
                w.s.copy(from, w.at(any), rights)
            }
            10 => {
                w.s.mint(root(NTFN), w.at(any), Rights::WRITE, 1 << next(64))
            }
            _ => {
                let target =
                    [root(NTFN), root(MEMORY), root(thread)][usize::try_from(next(3)).unwrap()];
                if next(4) == 0 {
                    w.s.revoke(target, 1).map(|_| ())
                } else if next(8) == 0 {
                    w.s.delete(target, 1).map(|_| ())
                } else {
                    Err(Error::BadArgument)
                }
            }
        };
        match r {
            Ok(()) => ok += 1,
            Err(Error::Internal) => panic!("step {step}: internal"),
            Err(_) => {
                refused += 1;
                assert!(
                    w.s == before,
                    "step {step}: a refused call changed something"
                );
            }
        }
        if let Err(v) = w.s.check() {
            panic!("step {step}: {v:?}");
        }
    }
    // The walk went everywhere it was meant to.
    assert!(ok > steps / 20 && refused > steps / 20, "{ok} {refused}");
    assert!(
        woke > 0 && away > 0 && had > 0 && bound > 0,
        "{woke} {away} {had} {bound}"
    );
}

/// One call of the enumeration below.
#[derive(Clone, Copy, Debug)]
enum Op {
    Wait(usize, u16),
    Signal(u16),
    Delete(u16),
    DeleteOriginal,
    Revoke(u32),
    Copy(u16, bool),
    Suspend(u16),
    Resume(u16),
}

/// Every sequence of signals, waits and what takes a capability or
/// stops a thread, up to a depth, from the world above: two threads
/// that may wait, each with its own read copy, a badged and a plain
/// write copy, and a revoke of the original among the calls. After
/// every call: the invariants, a refused call changed nothing, and
/// the rules of a signal and of a wait. The random walk may miss the
/// short sequence that matters (a waiter whose own copy went while
/// the other reader waits, then a signal); this does not.
#[test]
fn every_short_sequence_of_signals_waits_and_revokes_keeps_the_rules() {
    use std::collections::HashSet;
    let depth: usize = std::env::var("COLUMEN_NOTIFY_DEPTH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(7);
    let w = world();
    let (bx, n) = (w.bx, w.n);
    let threads = [w.a, w.b];
    let at = |i: u16| slot(bx, i);
    let mut ops = Vec::new();
    for (who, via) in [(0, WAIT_A), (1, WAIT_B), (1, WAIT_A)] {
        ops.push(Op::Wait(who, via));
    }
    ops.extend([Op::Signal(BIT_2), Op::Signal(PLAIN), Op::Signal(WAIT_A)]);
    ops.extend([Op::Delete(WAIT_A), Op::Delete(WAIT_B), Op::DeleteOriginal]);
    ops.extend([Op::Revoke(1), Op::Revoke(1_000)]);
    ops.extend([Op::Copy(WAIT_A, true), Op::Copy(WAIT_A, false)]);
    ops.extend([Op::Suspend(A), Op::Resume(A)]);

    let mut seen: HashSet<S> = HashSet::new();
    let mut level = vec![w.s.clone()];
    seen.insert(w.s);
    let (mut woke, mut away, mut kept, mut had, mut bound, mut displaced) = (0, 0, 0, 0, 0, 0);
    let mut calls = 0_u64;
    for _ in 0..depth {
        let mut next = Vec::new();
        for before in &level {
            for op in &ops {
                let mut s = before.clone();
                calls += 1;
                let waits = |s: &S| threads.map(|t| (s.wait_of(t), s.answer(t)));
                let changed = |s: &S| {
                    waits(before)
                        .iter()
                        .zip(&waits(s))
                        .filter(|(b, a)| b != a)
                        .count()
                };
                let held = before.bits_of(n);
                let r = match *op {
                    Op::Signal(via) => {
                        let bits = before.cap(at(via)).unwrap().map_or(0, |c| c.badge.max(1));
                        s.signal(at(via)).map(|how| match how {
                            Signalled::Kept => {
                                kept += 1;
                                assert_eq!(changed(&s), 0, "{op:?}");
                                assert_eq!(s.bits_of(n), held | bits);
                                assert_eq!(before.waiter_of(n), None);
                            }
                            Signalled::Woke(t) => {
                                woke += 1;
                                assert_eq!(changed(&s), 1);
                                assert_eq!(before.waiter_of(n), Some(t));
                                assert_eq!((held, s.bits_of(n)), (0, 0));
                                assert_eq!(s.answer(t), Some(Ok(bits)));
                                assert_eq!(s.waiter_of(n), None);
                                // It still had its capability, to read.
                                let Some(Wait::Notified { at: named, .. }) = before.wait_of(t)
                                else {
                                    panic!()
                                };
                                let cap = before
                                    .cap(slot(named.root, named.addr.index))
                                    .unwrap()
                                    .unwrap();
                                assert!(cap.obj == n && cap.rights.contains(Rights::READ));
                            }
                            Signalled::SentAway(t) => {
                                away += 1;
                                assert_eq!(changed(&s), 1);
                                assert_eq!(before.waiter_of(n), Some(t));
                                assert!(matches!(s.answer(t), Some(Err(_))));
                                assert_eq!(s.bits_of(n), held | bits);
                                assert_eq!(s.waiter_of(n), None);
                            }
                        })
                    }
                    Op::Wait(who, via) => {
                        let t = threads[who];
                        let was = before.waiter_of(n);
                        let r = s.wait_on(t, at(via));
                        bound += usize::from(r == Err(Error::AlreadyBound));
                        if r.is_ok() {
                            // Only through a capability to read it.
                            let cap = before.cap(at(via)).unwrap().unwrap();
                            assert!(cap.obj == n && cap.rights.contains(Rights::READ));
                        }
                        r.map(|how| match how {
                            Waited::Had(word) => {
                                had += 1;
                                assert!(word != 0 && word == held && s.bits_of(n) == 0);
                                assert_eq!(s.waiter_of(n), was);
                                assert_eq!(s.answer(t), Some(Ok(word)));
                            }
                            Waited::Waits => {
                                assert_eq!(held, 0);
                                assert_eq!(s.waiter_of(n), Some(t));
                                // Whoever waited before was sent away,
                                // and only that thread besides.
                                if let Some(other) = was {
                                    displaced += 1;
                                    assert!(other != t);
                                    assert!(matches!(s.answer(other), Some(Err(_))));
                                    assert_eq!(s.wait_of(other), None);
                                }
                            }
                        })
                    }
                    Op::Delete(i) => s.delete(at(i), 1).map(|_| ()),
                    Op::DeleteOriginal => s.delete(root(NTFN), 1).map(|_| ()),
                    Op::Revoke(budget) => s.revoke(root(NTFN), budget).map(|_| ()),
                    Op::Copy(i, read) => {
                        let rights = if read { Rights::READ } else { Rights::WRITE };
                        s.copy(root(NTFN), at(i), rights)
                    }
                    Op::Suspend(t) => s.suspend(root(t)),
                    Op::Resume(t) => s.resume(root(t)),
                };
                match r {
                    Ok(()) => {}
                    Err(Error::Internal) => panic!("{op:?}: internal"),
                    Err(_) => assert!(s == *before, "{op:?}: a refused call changed something"),
                }
                if let Err(v) = s.check() {
                    panic!("{op:?}: {v:?}");
                }
                // A thread waits only with the place its own, and the
                // word is empty while one waits.
                if let Some(t) = s.waiter_of(n) {
                    assert!(matches!(s.wait_of(t), Some(Wait::Notified { .. })));
                    assert_eq!(s.bits_of(n), 0);
                }
                if seen.insert(s.clone()) {
                    next.push(s);
                }
            }
        }
        level = next;
    }
    assert!(seen.len() > 500, "{} states", seen.len());
    assert!(
        woke > 0 && away > 0 && kept > 0 && had > 0 && bound > 0 && displaced > 0,
        "{woke} {away} {kept} {had} {bound} {displaced} in {calls} calls"
    );
}
