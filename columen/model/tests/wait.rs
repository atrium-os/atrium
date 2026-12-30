//! Waiting at an endpoint: calls, receives, replies and what ends a wait
//! (kernel spec §6.1, §6.1.2).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{
    Accept, Answered, Error, Give, Kind, ObjId, Progress, Rights, Signalled, SlotAddr, SlotRef,
    State, Wait, FOREVER,
};

const CN: usize = 16;
type S = State<28, CN>;
const BIG: u32 = 1_000_000;

fn slot(cnode: ObjId, index: u16) -> SlotRef {
    SlotRef { cnode, index }
}
fn root(index: u16) -> SlotRef {
    slot(S::ROOT_CNODE, index)
}
const U: SlotRef = S::BOOT_UNTYPED_SLOT;
// Three threads; their address space; untyped memory with the endpoint
// and the Reply object made from it; a CNode for the rest.
const A: u16 = 2;
const B: u16 = 3;
const C: u16 = 4;
const SPACE: u16 = 5;
const MEMORY: u16 = 6;
const EP: u16 = 7;
const REPLY: u16 = 8;
const BOX: u16 = 9;
const FREE: [u16; 2] = [10, 11];
// In the box: three SchedContexts, then the callers' endpoint
// capabilities (badged 1 and 3 for A and C), something to pass along,
// and free slots.
const VIA_A: u16 = 3;
const VIA_C: u16 = 4;
const GIFT: u16 = 5;
const OUT: [u16; 3] = [6, 7, 8];
const BACK: [u16; 2] = [9, 10];
const SPARE: u16 = 11;

struct W {
    s: S,
    bx: ObjId,
    a: ObjId,
    b: ObjId,
    c: ObjId,
    ep: ObjId,
    reply: ObjId,
}

impl W {
    fn at(&self, index: u16) -> SlotRef {
        slot(self.bx, index)
    }
    fn call(&mut self, who: ObjId, via: u16, items: &[(u16, Give)]) -> Result<(), Error> {
        let items: Vec<_> = items.iter().map(|(i, g)| (self.at(*i), *g)).collect();
        let back = BACK.map(|i| self.at(i));
        self.s
            .call(who, self.at(via), &items, &back, Accept::ANY, BIG)
            .whole()
    }
    fn recv(&mut self, who: ObjId) -> Result<(), Error> {
        let out = OUT.map(|i| self.at(i));
        self.s
            .recv(who, root(EP), root(REPLY), &out, Accept::ANY, BIG)
            .whole()
    }
    fn has(&self, index: u16) -> bool {
        self.s.cap(self.at(index)).unwrap().is_some()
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
    s.retype(root(MEMORY), Kind::Endpoint, 0, &[root(EP)])
        .unwrap();
    s.retype(root(MEMORY), Kind::Reply, 0, &[root(REPLY)])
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
    let send = Rights::WRITE.union(Rights::GRANT);
    s.mint(root(EP), slot(bx, VIA_A), send, 1).unwrap();
    s.mint(root(EP), slot(bx, VIA_C), send, 3).unwrap();
    s.copy(root(SPACE), slot(bx, GIFT), Rights::READ).unwrap();
    s.check().unwrap();
    W {
        a: obj(&s, root(A)),
        b: obj(&s, root(B)),
        c: obj(&s, root(C)),
        ep: obj(&s, root(EP)),
        reply: obj(&s, root(REPLY)),
        bx,
        s,
    }
}

const COPY: Give = Give::Copy(Rights::READ);

/// A call made with budget to spare is not preempted.
trait Whole {
    fn whole(self) -> Result<(), Error>;
}
impl Whole for Result<Progress, Error> {
    fn whole(self) -> Result<(), Error> {
        self.map(|p| assert_eq!(p, Progress::Done))
    }
}

/// A caller with no receiver waits, its capabilities still its own; the
/// receive that meets it makes the transfer; the answer lets it go.
#[test]
fn a_call_waits_for_a_receiver_and_then_for_the_answer() {
    let mut w = world();
    assert_eq!(w.call(w.a, VIA_A, &[(GIFT, Give::Move)]), Ok(()));
    w.s.check().unwrap();
    assert!(matches!(w.s.wait_of(w.a), Some(Wait::Calling { .. })));
    assert!(!w.s.can_run(w.a));
    assert_eq!(w.s.waiters(w.ep), 1);
    // Nothing is in flight.
    assert!(w.has(GIFT) && !w.has(OUT[0]));
    // A thread that waits makes no other call.
    assert_eq!(w.call(w.a, VIA_A, &[]), Err(Error::NotConfigured));
    assert_eq!(w.recv(w.a), Err(Error::NotConfigured));

    assert_eq!(w.recv(w.b), Ok(()));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(w.b), Some(Ok(1)));
    assert!(w.s.can_run(w.b) && w.s.wait_of(w.b).is_none());
    assert!(!w.has(GIFT) && w.has(OUT[0]));
    assert!(matches!(w.s.wait_of(w.a), Some(Wait::Answering { .. })));
    assert_eq!(w.s.held_by(w.reply), Some(w.a));
    assert_eq!(w.s.waiters(w.ep), 0);
    // The Reply is in use: no second receive with it.
    assert_eq!(w.recv(w.b), Err(Error::ReplyUsed));

    // The answer carries a capability back.
    assert_eq!(
        w.s.reply(root(REPLY), &[(w.at(OUT[0]), COPY)]),
        Ok(Answered::Whole)
    );
    w.s.check().unwrap();
    assert_eq!(w.s.answer(w.a), Some(Ok(0)));
    assert!(w.s.can_run(w.a) && w.has(BACK[0]));
    assert_eq!(w.s.held_by(w.reply), None);
    assert_eq!(w.s.reply(root(REPLY), &[]), Err(Error::ReplyUsed));
}

/// The other order: the receiver waits, and the call is delivered at
/// once.
#[test]
fn a_receiver_that_waits_is_met_by_the_call() {
    let mut w = world();
    assert_eq!(w.recv(w.b), Ok(()));
    w.s.check().unwrap();
    assert!(matches!(w.s.wait_of(w.b), Some(Wait::Receiving { .. })));
    assert_eq!(w.s.held_by(w.reply), Some(w.b));
    assert!(!w.s.can_run(w.b));
    // A call that cannot be delivered is refused, and the receiver
    // still waits: nothing has changed.
    let before = w.s.clone();
    assert_eq!(w.call(w.a, VIA_A, &[(SPARE, COPY)]), Err(Error::EmptySlot));
    assert!(w.s == before);
    // More than the receiver named slots for: the caller's doing.
    let many = [(GIFT, COPY), (VIA_A, COPY), (VIA_C, COPY), (GIFT, COPY)];
    assert_eq!(w.call(w.a, VIA_A, &many), Err(Error::BadArgument));
    assert!(w.s == before);

    assert_eq!(w.call(w.c, VIA_C, &[(GIFT, COPY)]), Ok(()));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(w.b), Some(Ok(3)));
    assert!(w.s.can_run(w.b) && w.has(OUT[0]) && w.has(GIFT));
    assert_eq!(w.s.held_by(w.reply), Some(w.c));
    assert!(matches!(w.s.wait_of(w.c), Some(Wait::Answering { .. })));
}

/// Callers are served in the order they came.
#[test]
fn callers_are_served_in_the_order_they_came() {
    for first_is_c in [false, true] {
        let mut w = world();
        let order = if first_is_c {
            [(w.c, VIA_C, 3), (w.a, VIA_A, 1)]
        } else {
            [(w.a, VIA_A, 1), (w.c, VIA_C, 3)]
        };
        for (who, via, _) in order {
            assert_eq!(w.call(who, via, &[]), Ok(()));
        }
        assert_eq!(w.s.waiters(w.ep), 2);
        for (who, _, badge) in order {
            assert_eq!(w.recv(w.b), Ok(()));
            assert_eq!(w.s.answer(w.b), Some(Ok(badge)));
            assert_eq!(w.s.held_by(w.reply), Some(who));
            assert_eq!(w.s.reply(root(REPLY), &[]), Ok(Answered::Whole));
            w.s.check().unwrap();
        }
        assert_eq!(w.s.waiters(w.ep), 0);
    }
}

/// Of those that wait the highest level is served first, whenever it
/// came and whenever it got that level; and of one level whoever has
/// waited longest, also when the two were not of one level all along
/// (kernel spec §8.3, step 2).
#[test]
fn the_highest_level_that_waits_is_served_first() {
    let control = S::sched_control_slot();
    // How the levels of A and C are changed while they wait, and which
    // badge is served first.
    for (changes, first) in [
        (&[][..], 1),
        (&[(2, 5)], 3),
        (&[(0, 5)], 1),
        (&[(2, 5), (0, 5)], 1),
        (&[(2, 5), (2, 0)], 1),
        (&[(0, 5), (2, 63)], 3),
    ] {
        let mut w = world();
        let (a, b, c) = (w.a, w.b, w.c);
        assert_eq!(w.call(a, VIA_A, &[]), Ok(()));
        assert_eq!(w.call(c, VIA_C, &[]), Ok(()));
        for (sched, level) in changes {
            let sched = w.at(*sched);
            let set = w.s.set_sched_priority(control, sched, *level, 63);
            assert_eq!(set, Ok(()));
        }
        assert_eq!(w.recv(b), Ok(()));
        assert_eq!(w.s.answer(b), Some(Ok(first)), "{changes:?}");
    }
}

/// What is taken from a caller while it waits is not delivered, and a
/// caller whose endpoint capability is taken is not served. The receive
/// returns each its error and goes on.
#[test]
fn a_queued_call_is_judged_when_it_is_met() {
    // (what happens while A waits, what A's call returns)
    type Meanwhile = fn(&mut W);
    let cases: [(Meanwhile, Error); 4] = [
        (
            |w| w.s.delete(w.at(GIFT), BIG).map(|_| ()).unwrap(),
            Error::EmptySlot,
        ),
        (
            |w| w.s.delete(w.at(VIA_A), BIG).map(|_| ()).unwrap(),
            Error::EmptySlot,
        ),
        (
            |w| {
                // Its endpoint capability replaced by one that may not
                // pass capabilities.
                w.s.delete(w.at(VIA_A), BIG).unwrap();
                w.s.mint(root(EP), w.at(VIA_A), Rights::WRITE, 1).unwrap();
            },
            Error::NoRights,
        ),
        (
            |w| {
                let (from, to) = (w.at(GIFT), w.at(SPARE));
                w.s.move_cap(from, to).unwrap();
            },
            Error::EmptySlot,
        ),
    ];
    for (meanwhile, error) in cases {
        let mut w = world();
        assert_eq!(w.call(w.a, VIA_A, &[(GIFT, COPY)]), Ok(()));
        assert_eq!(w.call(w.c, VIA_C, &[]), Ok(()));
        meanwhile(&mut w);
        w.s.check().unwrap();
        assert_eq!(w.recv(w.b), Ok(()));
        w.s.check().unwrap();
        // A is out with its error; C, behind it, is served.
        assert_eq!(w.s.answer(w.a), Some(Err(error)));
        assert!(w.s.can_run(w.a) && w.s.wait_of(w.a).is_none());
        assert_eq!(w.s.answer(w.b), Some(Ok(3)));
        assert_eq!(w.s.held_by(w.reply), Some(w.c));
        assert!(!w.has(OUT[0]));
    }
    // With nobody behind it, the receiver waits.
    let mut w = world();
    assert_eq!(w.call(w.a, VIA_A, &[(GIFT, COPY)]), Ok(()));
    w.s.delete(w.at(GIFT), BIG).unwrap();
    assert_eq!(w.recv(w.b), Ok(()));
    assert_eq!(w.s.answer(w.a), Some(Err(Error::EmptySlot)));
    assert!(matches!(w.s.wait_of(w.b), Some(Wait::Receiving { .. })));
    w.s.check().unwrap();
}

/// What a receive and a call check before anybody waits.
#[test]
fn a_receive_is_checked_before_it_waits() {
    let mut w = world();
    let out = OUT.map(|i| w.at(i));
    let any = Accept::ANY;
    let before = w.s.clone();
    let b = w.b;
    assert_eq!(
        w.s.recv(b, w.at(VIA_A), root(REPLY), &out, any, BIG)
            .whole(),
        Err(Error::NoRights)
    );
    assert_eq!(
        w.s.recv(b, root(SPACE), root(REPLY), &out, any, BIG)
            .whole(),
        Err(Error::WrongKind)
    );
    assert_eq!(
        w.s.recv(b, root(EP), root(EP), &out, any, BIG).whole(),
        Err(Error::WrongKind)
    );
    assert_eq!(
        w.s.recv(b, root(EP), root(FREE[0]), &out, any, BIG).whole(),
        Err(Error::EmptySlot)
    );
    assert_eq!(
        w.s.recv(b, root(EP), root(REPLY), &[out[0], out[0]], any, BIG)
            .whole(),
        Err(Error::BadArgument)
    );
    assert_eq!(
        w.s.recv(b, root(EP), root(REPLY), &[w.at(GIFT)], any, BIG)
            .whole(),
        Err(Error::OccupiedSlot)
    );
    assert!(w.s == before);
    w.s.copy(root(REPLY), root(FREE[0]), Rights::READ).unwrap();
    assert_eq!(
        w.s.recv(b, root(EP), root(FREE[0]), &out, any, BIG).whole(),
        Err(Error::NoRights)
    );
    // A call: the sender's side as for a send.
    assert_eq!(w.call(w.a, GIFT, &[]), Err(Error::WrongKind));
    assert_eq!(w.call(w.a, OUT[0], &[]), Err(Error::EmptySlot));
    let four = [(GIFT, COPY); 4];
    assert_eq!(w.call(w.a, VIA_A, &four), Err(Error::BadArgument));
    w.s.mint(root(EP), w.at(OUT[2]), Rights::WRITE, 9).unwrap();
    assert_eq!(w.call(w.a, OUT[2], &[(GIFT, COPY)]), Err(Error::NoRights));
    assert_eq!(w.call(w.a, OUT[2], &[]), Ok(()));
    // A thread that is stopped neither calls nor receives.
    w.s.suspend(root(C)).unwrap();
    assert_eq!(w.call(w.c, VIA_C, &[]), Err(Error::NotConfigured));
    assert_eq!(w.recv(w.c), Err(Error::NotConfigured));
}

/// `Send` delivers to a receiver that waits, or not at all.
#[test]
fn a_send_needs_a_receiver_that_is_waiting() {
    let mut w = world();
    let before = w.s.clone();
    let item = [(w.at(GIFT), Give::Move)];
    assert_eq!(
        w.s.send_now(w.at(VIA_A), &item, BIG).whole(),
        Err(Error::NotReady)
    );
    assert!(w.s == before);
    // A queued caller is not a receiver.
    w.call(w.c, VIA_C, &[]).unwrap();
    assert_eq!(
        w.s.send_now(w.at(VIA_A), &item, BIG).whole(),
        Err(Error::NotReady)
    );
    let mut w = world();
    w.recv(w.b).unwrap();
    assert_eq!(w.s.send_now(w.at(VIA_A), &item, BIG).whole(), Ok(()));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(w.b), Some(Ok(1)));
    assert!(w.s.can_run(w.b) && w.has(OUT[0]) && !w.has(GIFT));
    // Nobody is owed an answer.
    assert_eq!(w.s.held_by(w.reply), None);
    assert_eq!(w.s.reply(root(REPLY), &[]), Err(Error::ReplyUsed));
}

/// An answer the caller does not accept lets the caller go with that
/// error and leaves the capabilities with the server.
#[test]
fn an_answer_is_under_what_the_caller_accepts() {
    let mut w = world();
    let back = [w.at(BACK[0])];
    let via = w.at(VIA_A);
    w.s.call(w.a, via, &[], &back, Accept::COPIES, BIG)
        .whole()
        .unwrap();
    w.recv(w.b).unwrap();
    let before = w.s.clone();
    let gift = w.at(GIFT);
    // What the caller does not accept, and more than it named slots
    // for: the caller's loss. It is let go with the reason, nothing
    // moves, and the Reply object is free (review finding C-K4-1).
    for (items, error) in [
        (vec![(gift, Give::Move)], Error::NotAccepted),
        (vec![(gift, COPY), (root(SPACE), COPY)], Error::OccupiedSlot),
    ] {
        w.s = before.clone();
        assert_eq!(
            w.s.reply(root(REPLY), &items),
            Ok(Answered::WithoutCapabilities)
        );
        assert_eq!(w.s.answer(w.a), Some(Err(error)));
        assert_eq!(w.s.held_by(w.reply), None);
        assert!(w.s.cap(gift).unwrap().is_some() && !w.has(BACK[0]));
        assert!(w.s.can_run(w.a));
        assert_eq!(w.s.reply(root(REPLY), &[]), Err(Error::ReplyUsed));
        w.s.check().unwrap();
    }
    // The server's own mistakes are refused to it, the caller held.
    w.s = before.clone();
    assert_eq!(
        w.s.reply(root(REPLY), &[(gift, COPY), (gift, COPY)]),
        Err(Error::BadArgument)
    );
    assert_eq!(
        w.s.reply(root(REPLY), &[(w.at(BACK[0]), COPY)]),
        Err(Error::EmptySlot)
    );
    assert!(w.s == before);
    assert_eq!(w.s.held_by(w.reply), Some(w.a));
    assert_eq!(w.s.reply(root(REPLY), &[(gift, COPY)]), Ok(Answered::Whole));
    assert!(w.has(BACK[0]) && w.s.can_run(w.a));
    w.s.check().unwrap();
}

/// Suspending or destroying a thread takes it out of its queue or off
/// its Reply object, in that call.
#[test]
fn a_thread_that_is_stopped_or_destroyed_waits_nowhere() {
    for destroy in [false, true] {
        let stop = |w: &mut W, thread: u16| {
            if destroy {
                assert_eq!(w.s.delete(root(thread), 1), Ok(Progress::Done));
            } else {
                w.s.suspend(root(thread)).unwrap();
            }
            w.s.check().unwrap();
        };
        // Queued.
        let mut w = world();
        w.call(w.a, VIA_A, &[]).unwrap();
        stop(&mut w, A);
        assert_eq!(w.s.waiters(w.ep), 0);
        assert_eq!(w.s.wait_of(w.a), None);
        if !destroy {
            assert_eq!(w.s.answer(w.a), Some(Err(Error::Cancelled)));
            // Resumed, it is not back in the queue.
            w.s.resume(root(A)).unwrap();
            assert!(w.s.can_run(w.a));
        }
        w.recv(w.b).unwrap();
        assert!(matches!(w.s.wait_of(w.b), Some(Wait::Receiving { .. })));
        // Receiving.
        stop(&mut w, B);
        assert_eq!(w.s.held_by(w.reply), None);
        assert_eq!(w.s.waiters(w.ep), 0);
        // Held by the Reply: the server's answer finds nobody.
        w.recv(w.c).unwrap();
        let mut w2 = world();
        w2.recv(w2.b).unwrap();
        w2.call(w2.a, VIA_A, &[]).unwrap();
        stop(&mut w2, A);
        assert_eq!(w2.s.held_by(w2.reply), None);
        assert_eq!(w2.s.reply(root(REPLY), &[]), Err(Error::ReplyUsed));
        // And the Reply can be used again.
        assert_eq!(w2.recv(w2.b), Ok(()));
        w2.s.check().unwrap();
    }
}

/// A Reply object that is destroyed lets go of the thread it holds.
#[test]
fn a_reply_object_that_goes_lets_its_thread_go() {
    // Holding a caller.
    let mut w = world();
    w.recv(w.b).unwrap();
    w.call(w.a, VIA_A, &[]).unwrap();
    assert_eq!(w.s.delete(root(REPLY), 1), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(w.a), Some(Err(Error::PeerGone)));
    assert!(w.s.can_run(w.a));
    // Holding a receiver that waits.
    let mut w = world();
    w.recv(w.b).unwrap();
    assert_eq!(w.s.delete(root(REPLY), 1), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(w.b), Some(Err(Error::PeerGone)));
    assert!(w.s.can_run(w.b));
    assert_eq!(w.s.waiters(w.ep), 0);
    // A copy keeps it.
    let mut w = world();
    w.s.copy(root(REPLY), root(FREE[0]), Rights::ALL).unwrap();
    w.recv(w.b).unwrap();
    assert_eq!(w.s.delete(root(REPLY), 1), Ok(Progress::Done));
    assert_eq!(w.s.held_by(w.reply), Some(w.b));
    w.s.check().unwrap();
}

/// An endpoint with threads waiting is destroyed a waiter a step, by
/// whoever removes its last capability; nobody new waits there
/// meanwhile, and the count of waiters only falls.
#[test]
fn destroying_an_endpoint_costs_a_step_for_each_thread_waiting() {
    // 0: delete the last capability. 1: revoke the memory it was made
    // from. 2: delete the CNode that holds the last capability.
    for way in 0..3 {
        for receiver in [false, true] {
            let mut w = world();
            // The callers' capabilities aside: one capability is left.
            for via in [VIA_A, VIA_C] {
                w.s.delete(w.at(via), BIG).unwrap();
            }
            let last = if way == 2 {
                let to = w.at(OUT[2]);
                w.s.move_cap(root(EP), to).unwrap();
                w.s.move_cap(root(BOX), root(FREE[1])).unwrap();
                to
            } else {
                root(EP)
            };
            // Without waiters it goes in one step, like any leaf.
            if way == 0 {
                let mut quiet = w.s.clone();
                assert_eq!(quiet.delete(last, 1), Ok(Progress::Done));
            }
            for who in [w.a, w.c] {
                // Each waits through the one capability.
                assert_eq!(
                    w.s.call(who, last, &[], &[], Accept::ANY, BIG).whole(),
                    Ok(())
                );
            }
            let mut expected = 2;
            if receiver {
                // A receiver cannot wait where callers do; one caller
                // is served instead and leaves the queue.
                let out = [];
                assert_eq!(
                    w.s.recv(w.b, last, root(REPLY), &out, Accept::ANY, BIG)
                        .whole(),
                    Ok(())
                );
                expected = 1;
            }
            assert_eq!(w.s.waiters(w.ep), expected);
            w.s.check().unwrap();
            let mut rounds = 0;
            let mut waiting = expected;
            loop {
                let r = match way {
                    0 => w.s.delete(last, 1),
                    1 => w.s.revoke(root(MEMORY), 1),
                    _ => w.s.delete(root(FREE[1]), 1),
                }
                .unwrap();
                w.s.check().unwrap();
                rounds += 1;
                let now = w.s.waiters(w.ep);
                assert!(now <= waiting, "waiters grew");
                waiting = now;
                if r == Progress::Done {
                    break;
                }
                // Nobody joins a queue that is being emptied.
                if way != 1 {
                    let mut x = w.s.clone();
                    assert!(x
                        .call(w.b, last, &[], &[], Accept::ANY, BIG)
                        .whole()
                        .is_err());
                    assert!(x
                        .recv(w.b, last, root(REPLY), &[], Accept::ANY, BIG)
                        .whole()
                        .is_err());
                    assert!(x.send_now(last, &[], BIG).whole().is_err());
                }
                assert!(rounds < 200);
            }
            if way == 2 {
                // The box was made from other memory than the endpoint.
                // Its deleter does not pay for the endpoint's waiters:
                // the endpoint is set aside, dead, with its queue, for
                // whoever takes its memory back (review finding C50-5).
                assert_eq!(waiting, expected);
                assert_eq!(w.s.object_kind(w.ep), Some(Kind::Endpoint));
                assert!(rounds <= 2 * CN + 4, "{rounds}");
                let mut more = 0;
                while w.s.revoke(root(MEMORY), 1).unwrap() == Progress::Preempted {
                    w.s.check().unwrap();
                    let now = w.s.waiters(w.ep);
                    assert!(now <= waiting, "waiters grew");
                    waiting = now;
                    more += 1;
                    assert!(more < 200);
                }
                w.s.check().unwrap();
                assert_eq!(w.s.object_kind(w.ep), None);
                assert!(more >= expected);
                waiting = 0;
            } else {
                // At least a step for each waiter, and one to begin.
                assert!(rounds > expected, "{way} {receiver}: {rounds}");
            }
            assert_eq!(waiting, 0);
            if way == 0 {
                assert_eq!(rounds, expected + 2);
            }
            for who in [w.a, w.c] {
                if receiver && who == w.a && way == 0 {
                    // Served before the endpoint went: its call goes
                    // on, held by the Reply.
                    assert_eq!(w.s.held_by(w.reply), Some(who));
                    continue;
                }
                // Woken, by the endpoint going or, for the one that was
                // served, by the Reply going with the same memory.
                assert_eq!(w.s.answer(who), Some(Err(Error::PeerGone)), "{way}");
                assert_eq!(w.s.wait_of(who), None);
                // (The box held the threads' time.)
                assert!(way == 2 || w.s.can_run(who));
            }
        }
    }
}

/// A thread that waits has given up its revoke, as one that is
/// suspended has.
#[test]
fn a_thread_that_waits_gives_up_its_revoke() {
    for receive in [false, true] {
        let mut w = world();
        // Something below the space capability to revoke.
        let who = if receive { w.b } else { w.a };
        w.s.copy_owner(root(SPACE), root(FREE[0]), Rights::ALL)
            .unwrap();
        w.s.copy(root(FREE[0]), w.at(SPARE), Rights::READ).unwrap();
        w.s.copy(root(FREE[0]), w.at(12), Rights::READ).unwrap();
        assert_eq!(
            w.s.revoke_as(who, root(FREE[0]), 1),
            Ok(Progress::Preempted)
        );
        assert_eq!(w.s.revoker(root(FREE[0])), Some(who));
        if receive {
            w.recv(who).unwrap();
        } else {
            w.call(who, VIA_A, &[]).unwrap();
        }
        w.s.check().unwrap();
        assert_eq!(w.s.revoker(root(FREE[0])), None);
        // Derivation is free again.
        assert_eq!(w.s.copy(root(FREE[0]), root(FREE[1]), Rights::READ), Ok(()));
    }
}

/// Every reachable mix: a long random walk over calls, receives,
/// answers, sends, suspends, resumes and deletes, with the invariants
/// checked at every step, a refused call changing nothing, and no
/// thread left waiting at an endpoint or on a Reply that is gone.
#[test]
fn a_random_walk_keeps_the_waiting_invariants() {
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
    let (mut ok, mut refused, mut met, mut woken) = (0, 0, 0, 0);
    // Calls that sent receivers away and then met their own error.
    let mut worked = 0_usize;
    for step in 0..steps {
        if next(400) == 0 {
            w.s = fresh.clone();
        }
        let who = [w.a, w.b, w.c][usize::try_from(next(3)).unwrap()];
        let thread = [A, B, C][usize::try_from(next(3)).unwrap()];
        let via = [VIA_A, VIA_C][usize::try_from(next(2)).unwrap()];
        let any = [GIFT, OUT[0], OUT[1], BACK[0], VIA_A][usize::try_from(next(5)).unwrap()];
        let give = [Give::Move, COPY][usize::try_from(next(2)).unwrap()];
        let items: &[(u16, Give)] = if next(2) == 0 { &[] } else { &[(any, give)] };
        let before = w.s.clone();
        let r = match next(12) {
            0 | 1 => {
                let items: Vec<_> = items.iter().map(|(i, g)| (w.at(*i), *g)).collect();
                let back = BACK.map(|i| w.at(i));
                w.s.call(who, w.at(via), &items, &back, Accept::ANY, BIG)
                    .map(|p| worked += usize::from(p == Progress::Preempted))
            }
            2 | 3 => w.recv(who),
            4 | 5 => {
                let items: Vec<_> = items.iter().map(|(i, g)| (w.at(*i), *g)).collect();
                w.s.reply(root(REPLY), &items).map(|_| ())
            }
            6 => {
                let items: Vec<_> = items.iter().map(|(i, g)| (w.at(*i), *g)).collect();
                w.s.send_now(w.at(via), &items, BIG)
                    .map(|p| worked += usize::from(p == Progress::Preempted))
            }
            7 => w.s.suspend(root(thread)),
            8 => w.s.resume(root(thread)),
            9 => w.s.delete(w.at(any), 1).map(|_| ()),
            10 => w.s.copy(root(SPACE), w.at(any), Rights::READ),
            _ => {
                let target = [root(EP), root(REPLY), root(MEMORY), root(thread)]
                    [usize::try_from(next(4)).unwrap()];
                if next(4) == 0 {
                    w.s.revoke(target, 1).map(|_| ())
                } else if next(6) == 0 {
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
        for t in [w.a, w.b, w.c] {
            if matches!(w.s.wait_of(t), Some(Wait::Answering { .. })) {
                met += 1;
            }
            if matches!(w.s.answer(t), Some(Err(Error::PeerGone))) {
                woken += 1;
            }
        }
    }
    // The walk went everywhere it was meant to.
    assert!(ok > steps / 20 && refused > steps / 20, "{ok} {refused}");
    assert!(met > 0 && woken > 0 && worked > 0, "{met} {woken} {worked}");
}

/// What the receiver accepts holds whichever side waited first.
#[test]
fn a_waiting_receivers_filter_is_kept() {
    // The receiver waits: a call with what it does not take is refused.
    let mut w = world();
    let out = OUT.map(|i| w.at(i));
    let b = w.b;
    w.s.recv(b, root(EP), root(REPLY), &out, Accept::COPIES, BIG)
        .whole()
        .unwrap();
    let before = w.s.clone();
    assert_eq!(
        w.call(w.a, VIA_A, &[(GIFT, Give::Move)]),
        Err(Error::NotAccepted)
    );
    assert!(w.s == before);
    let gift = [(w.at(GIFT), Give::Move)];
    assert_eq!(
        w.s.send_now(w.at(VIA_A), &gift, BIG).whole(),
        Err(Error::NotAccepted)
    );
    assert!(w.s == before);
    assert_eq!(w.call(w.a, VIA_A, &[(GIFT, COPY)]), Ok(()));
    assert_eq!(w.s.answer(w.b), Some(Ok(1)));
    // The caller waits: the receive that meets it returns it the error.
    let mut w = world();
    w.call(w.a, VIA_A, &[(GIFT, Give::Move)]).unwrap();
    w.s.recv(b, root(EP), root(REPLY), &out, Accept::COPIES, BIG)
        .whole()
        .unwrap();
    assert_eq!(w.s.answer(w.a), Some(Err(Error::NotAccepted)));
    assert!(w.has(GIFT) && !w.has(OUT[0]));
    assert!(matches!(w.s.wait_of(w.b), Some(Wait::Receiving { .. })));
    w.s.check().unwrap();
}

/// Review finding C44-1: the right to receive goes when the capability
/// goes, for a receiver that already waits too.
#[test]
fn a_receiver_whose_capability_is_taken_gets_no_message() {
    // (what happens to the receiver while it waits, its error)
    type Meanwhile = fn(&mut W);
    let cases: [(Meanwhile, Error); 5] = [
        (
            |w| {
                // Replaced by one to another endpoint.
                w.s.delete(w.at(SPARE), BIG).unwrap();
                let to = w.at(SPARE);
                w.s.retype(root(MEMORY), Kind::Endpoint, 0, &[to]).unwrap();
            },
            Error::BadArgument,
        ),
        // Revoked from above.
        (
            |w| assert_eq!(w.s.revoke(root(FREE[0]), BIG), Ok(Progress::Done)),
            Error::EmptySlot,
        ),
        (
            |w| w.s.delete(w.at(SPARE), BIG).map(|_| ()).unwrap(),
            Error::EmptySlot,
        ),
        (
            |w| {
                // Replaced by one that may only send.
                w.s.delete(w.at(SPARE), BIG).unwrap();
                w.s.copy(root(FREE[0]), w.at(SPARE), Rights::WRITE).unwrap();
            },
            Error::NoRights,
        ),
        (
            |w| {
                w.s.delete(w.at(SPARE), BIG).unwrap();
                w.s.copy(root(SPACE), w.at(SPARE), Rights::READ).unwrap();
            },
            Error::WrongKind,
        ),
    ];
    for (meanwhile, error) in cases {
        for send in [false, true] {
            let mut w = world();
            // The receiver's only endpoint capability: a read-only copy
            // of a co-owner's.
            w.s.copy_owner(root(EP), root(FREE[0]), Rights::ALL)
                .unwrap();
            w.s.copy(root(FREE[0]), w.at(SPARE), Rights::READ).unwrap();
            let out = OUT.map(|i| w.at(i));
            let (b, at) = (w.b, w.at(SPARE));
            w.s.recv(b, at, root(REPLY), &out, Accept::ANY, BIG)
                .unwrap();
            meanwhile(&mut w);
            w.s.check().unwrap();
            if send {
                let gift = [(w.at(GIFT), Give::Move)];
                // The send that sent the receiver away says that it
                // worked; an error is for a call that changed nothing.
                assert_eq!(
                    w.s.send_now(w.at(VIA_A), &gift, BIG),
                    Ok(Progress::Preempted)
                );
                let after = w.s.clone();
                assert_eq!(w.s.send_now(w.at(VIA_A), &gift, BIG), Err(Error::NotReady));
                assert!(w.s == after);
            } else {
                assert_eq!(w.call(w.a, VIA_A, &[(GIFT, Give::Move)]), Ok(()));
                // The caller waits for a receiver that may receive.
                assert!(matches!(w.s.wait_of(w.a), Some(Wait::Calling { .. })));
            }
            w.s.check().unwrap();
            assert_eq!(w.s.answer(w.b), Some(Err(error)));
            assert!(w.s.wait_of(w.b).is_none() && w.s.can_run(w.b));
            assert_eq!(w.s.held_by(w.reply), None);
            assert!(w.has(GIFT) && !w.has(OUT[0]));
        }
    }
}

/// Review finding C44-2: a receiver that cannot take a message is taken
/// out of the queue, and the caller goes to the next; the caller is not
/// blamed.
#[test]
fn a_receiver_that_cannot_take_the_message_does_not_stall_the_endpoint() {
    for revoke in [false, true] {
        let mut w = world();
        // A second Reply object, for a second receiver: C, behind B,
        // receiving into the root task's free slot.
        w.s.retype(root(MEMORY), Kind::Reply, 0, &[root(FREE[1])])
            .unwrap();
        w.recv(w.b).unwrap();
        let c = w.c;
        w.s.recv(
            c,
            root(EP),
            root(FREE[1]),
            &[root(FREE[0])],
            Accept::ANY,
            BIG,
        )
        .unwrap();
        let via = w.at(VIA_A);
        let error = if revoke {
            // A revoke in progress on the CNode B receives into:
            // nothing can be placed there.
            w.s.copy_owner(root(BOX), root(13), Rights::ALL).unwrap();
            w.s.copy(root(13), w.at(SPARE), Rights::READ).unwrap();
            w.s.copy(root(13), w.at(12), Rights::READ).unwrap();
            assert_eq!(w.s.revoke(root(13), 1), Ok(Progress::Preempted));
            Error::RevokeInProgress
        } else {
            w.s.copy(root(SPACE), w.at(OUT[0]), Rights::READ).unwrap();
            Error::OccupiedSlot
        };
        w.s.check().unwrap();
        let a = w.a;
        assert_eq!(
            w.s.call(a, via, &[], &[], Accept::ANY, BIG),
            Ok(Progress::Done)
        );
        w.s.check().unwrap();
        // B is out with its own error; C, behind it, has the message.
        assert_eq!(w.s.answer(w.b), Some(Err(error)));
        assert!(w.s.wait_of(w.b).is_none());
        assert_eq!(w.s.answer(w.c), Some(Ok(1)));
        assert!(matches!(w.s.wait_of(w.a), Some(Wait::Answering { .. })));
        assert_eq!(w.s.held_by(w.reply), None);
    }
}

/// Review finding C44-3: sending the unservable away costs budget, a
/// unit each, and a call or receive that runs out is made again.
#[test]
fn sending_waiters_away_is_paid_for_a_step_each() {
    // Two callers that cannot be served: what they offered is gone.
    let mut w = world();
    w.call(w.a, VIA_A, &[(GIFT, COPY)]).unwrap();
    w.call(w.c, VIA_C, &[(GIFT, COPY)]).unwrap();
    w.s.delete(w.at(GIFT), BIG).unwrap();
    let out = OUT.map(|i| w.at(i));
    let b = w.b;
    let before = w.s.clone();
    let recv = |s: &mut S, budget| s.recv(b, root(EP), root(REPLY), &out, Accept::ANY, budget);
    assert_eq!(recv(&mut w.s, 0), Ok(Progress::Preempted));
    assert!(w.s == before);
    // One unit sends one caller away, and the next one needs another.
    assert_eq!(recv(&mut w.s, 1), Ok(Progress::Preempted));
    w.s.check().unwrap();
    assert_eq!(w.s.waiters(w.ep), 1);
    assert_eq!(w.s.answer(w.a), Some(Err(Error::EmptySlot)));
    assert!(w.s.can_run(w.b) && w.s.wait_of(w.c).is_some());
    assert_eq!(recv(&mut w.s, 1), Ok(Progress::Done));
    assert_eq!(w.s.answer(w.c), Some(Err(Error::EmptySlot)));
    assert!(matches!(w.s.wait_of(w.b), Some(Wait::Receiving { .. })));
    // Two receivers that cannot be served: their slots are taken.
    let mut w = world();
    w.s.retype(root(MEMORY), Kind::Reply, 0, &[root(FREE[1])])
        .unwrap();
    w.recv(w.b).unwrap();
    let c = w.c;
    w.s.recv(
        c,
        root(EP),
        root(FREE[1]),
        &[root(FREE[0])],
        Accept::ANY,
        BIG,
    )
    .unwrap();
    w.s.copy(root(SPACE), w.at(OUT[0]), Rights::READ).unwrap();
    w.s.copy(root(SPACE), root(FREE[0]), Rights::READ).unwrap();
    let (a, via) = (w.a, w.at(VIA_A));
    for send in [false, true] {
        let mut x = w.s.clone();
        let go = |x: &mut S, budget: u32| {
            if send {
                x.send_now(via, &[], budget)
            } else {
                x.call(a, via, &[], &[], Accept::ANY, budget)
            }
        };
        let before = x.clone();
        assert_eq!(go(&mut x, 0), Ok(Progress::Preempted));
        assert!(x == before);
        assert_eq!(go(&mut x, 1), Ok(Progress::Preempted));
        assert_eq!(x.waiters(w.ep), 1);
        x.check().unwrap();
        assert!(x.can_run(a));
        if send {
            assert_eq!(go(&mut x, 1), Ok(Progress::Preempted));
            assert_eq!(x.waiters(w.ep), 0);
            let after = x.clone();
            assert_eq!(go(&mut x, 1), Err(Error::NotReady));
            assert!(x == after);
        } else {
            assert_eq!(go(&mut x, 1), Ok(Progress::Done));
            assert!(matches!(x.wait_of(a), Some(Wait::Calling { .. })));
        }
        x.check().unwrap();
    }
}

/// Review finding C44-4: the slots a caller names for the answer are
/// empty when it calls.
#[test]
fn the_slots_for_an_answer_are_empty_when_the_call_is_made() {
    let mut w = world();
    let (a, via, gift) = (w.a, w.at(VIA_A), w.at(GIFT));
    let before = w.s.clone();
    assert_eq!(
        w.s.call(a, via, &[], &[gift], Accept::ANY, BIG),
        Err(Error::OccupiedSlot)
    );
    let back = w.at(BACK[0]);
    assert_eq!(
        w.s.call(a, via, &[], &[back, back], Accept::ANY, BIG),
        Err(Error::BadArgument)
    );
    assert!(w.s == before);
    // Filled afterwards: the caller is answered with that, and the
    // server's capability stays (review finding C-K4-1).
    w.call(w.a, VIA_A, &[]).unwrap();
    w.recv(w.b).unwrap();
    w.s.copy(root(SPACE), back, Rights::READ).unwrap();
    assert_eq!(
        w.s.reply(root(REPLY), &[(gift, COPY)]),
        Ok(Answered::WithoutCapabilities)
    );
    assert_eq!(w.s.answer(w.a), Some(Err(Error::OccupiedSlot)));
    assert_eq!(w.s.reply(root(REPLY), &[]), Err(Error::ReplyUsed));
}

/// Review finding C45-1: a receiver that can no longer answer is handed
/// no call. Its capability to the Reply object is judged at the meeting
/// with the rest.
#[test]
fn a_receiver_whose_reply_capability_is_taken_gets_no_call() {
    type Meanwhile = fn(&mut W);
    let cases: [(Meanwhile, Error); 4] = [
        // Revoked from above.
        (
            |w| assert_eq!(w.s.revoke(root(FREE[0]), BIG), Ok(Progress::Done)),
            Error::EmptySlot,
        ),
        (
            |w| {
                // Replaced by one that cannot answer.
                w.s.delete(w.at(SPARE), BIG).unwrap();
                w.s.copy(root(FREE[0]), w.at(SPARE), Rights::READ).unwrap();
            },
            Error::NoRights,
        ),
        (
            |w| {
                // Replaced by one to another Reply object.
                w.s.delete(w.at(SPARE), BIG).unwrap();
                let to = w.at(SPARE);
                w.s.retype(root(MEMORY), Kind::Reply, 0, &[to]).unwrap();
            },
            Error::BadArgument,
        ),
        (
            |w| {
                w.s.delete(w.at(SPARE), BIG).unwrap();
                w.s.copy(root(SPACE), w.at(SPARE), Rights::READ).unwrap();
            },
            Error::WrongKind,
        ),
    ];
    for (meanwhile, error) in cases {
        let mut w = world();
        // The receiver's only Reply capability: a copy of a co-owner's.
        w.s.copy_owner(root(REPLY), root(FREE[0]), Rights::ALL)
            .unwrap();
        let rw = Rights::READ.union(Rights::WRITE);
        w.s.copy(root(FREE[0]), w.at(SPARE), rw).unwrap();
        let out = OUT.map(|i| w.at(i));
        let (b, by) = (w.b, w.at(SPARE));
        w.s.recv(b, root(EP), by, &out, Accept::ANY, BIG).unwrap();
        meanwhile(&mut w);
        w.s.check().unwrap();
        assert_eq!(w.call(w.a, VIA_A, &[(GIFT, Give::Move)]), Ok(()));
        w.s.check().unwrap();
        // The caller is not held by a Reply nobody can answer through:
        // it waits for a receiver that can.
        assert!(matches!(w.s.wait_of(w.a), Some(Wait::Calling { .. })));
        assert_eq!(w.s.answer(w.b), Some(Err(error)));
        assert!(w.s.wait_of(w.b).is_none());
        assert_eq!(w.s.held_by(w.reply), None);
        assert!(w.has(GIFT) && !w.has(OUT[0]));
    }
}

/// Review finding C45-2: a wait keeps addresses and follows them again.
/// What a thread reached through a CNode capability when it began to
/// wait, and cannot reach when the transfer is made, is neither sent
/// nor received into.
#[test]
fn what_a_waiting_thread_can_no_longer_reach_is_not_transferred() {
    // The threads' root is the root task's CNode; the box is reached
    // through a second capability to it, which is what gets taken.
    const DOOR: u16 = FREE[0];
    let door = |index: u16| SlotAddr {
        via: Some(DOOR),
        index,
    };
    let own = |index: u16| SlotAddr { via: None, index };
    let start = || {
        let mut w = world();
        w.s.copy(root(BOX), root(DOOR), Rights::ALL).unwrap();
        for thread in [A, B] {
            w.s.set_root(root(thread), S::ROOT_CNODE_SLOT, BIG).unwrap();
        }
        w
    };
    let weaken = |w: &mut W, rights: Rights| {
        w.s.delete(root(DOOR), BIG).unwrap();
        w.s.copy(root(BOX), root(DOOR), rights).unwrap();
    };
    let from = door(VIA_A);

    // A queued caller. (what the door becomes, how the item is given,
    // what the caller's call returns: None if it is served)
    let cases = [
        (None, Give::Move, Some(Error::EmptySlot)),
        (None, COPY, Some(Error::EmptySlot)),
        // Moving out needs to read and write the CNode; copying, to read.
        (Some(Rights::READ), Give::Move, Some(Error::NoRights)),
        (Some(Rights::READ), COPY, None),
        (Some(Rights::WRITE), COPY, Some(Error::NoRights)),
        (Some(Rights::READ.union(Rights::WRITE)), Give::Move, None),
    ];
    for (becomes, give, error) in cases {
        let mut w = start();
        let a = w.a;
        assert_eq!(
            w.s.call_at(a, from, &[(door(GIFT), give)], &[], Accept::ANY, BIG),
            Ok(Progress::Done)
        );
        match becomes {
            Some(rights) => weaken(&mut w, rights),
            None => {
                w.s.delete(root(DOOR), BIG).unwrap();
            }
        }
        w.s.check().unwrap();
        assert_eq!(w.recv(w.b), Ok(()));
        w.s.check().unwrap();
        match error {
            Some(e) => {
                assert_eq!(w.s.answer(w.a), Some(Err(e)), "{becomes:?} {give:?}");
                assert!(w.has(GIFT) && !w.has(OUT[0]));
                assert!(matches!(w.s.wait_of(w.b), Some(Wait::Receiving { .. })));
            }
            None => {
                assert_eq!(w.s.answer(w.b), Some(Ok(1)), "{becomes:?} {give:?}");
                assert!(w.has(OUT[0]));
                assert_eq!(w.has(GIFT), give != Give::Move);
            }
        }
    }

    // A waiting receiver: placing into the box needs to write it.
    for (becomes, served) in [
        (None, false),
        (Some(Rights::READ), false),
        (Some(Rights::WRITE), true),
    ] {
        let mut w = start();
        let b = w.b;
        let at = own(EP);
        assert_eq!(
            w.s.recv_at(b, at, own(REPLY), &[door(OUT[0])], Accept::ANY, BIG),
            Ok(Progress::Done)
        );
        match becomes {
            Some(rights) => weaken(&mut w, rights),
            None => {
                w.s.delete(root(DOOR), BIG).unwrap();
            }
        }
        assert_eq!(w.call(w.a, VIA_A, &[(GIFT, COPY)]), Ok(()));
        w.s.check().unwrap();
        assert_eq!(w.has(OUT[0]), served, "{becomes:?}");
        if served {
            assert_eq!(w.s.answer(w.b), Some(Ok(1)));
        } else {
            let e = if becomes.is_some() {
                Error::NoRights
            } else {
                Error::EmptySlot
            };
            assert_eq!(w.s.answer(w.b), Some(Err(e)));
            assert!(matches!(w.s.wait_of(w.a), Some(Wait::Calling { .. })));
        }
    }

    // The caller's slots for the answer, when the answer comes.
    for (becomes, arrives) in [(Some(Rights::READ), false), (Some(Rights::WRITE), true)] {
        let mut w = start();
        let a = w.a;
        w.s.call_at(a, from, &[], &[door(BACK[0])], Accept::ANY, BIG)
            .unwrap();
        w.recv(w.b).unwrap();
        if let Some(rights) = becomes {
            weaken(&mut w, rights);
        }
        let gift = [(w.at(GIFT), COPY)];
        let r = w.s.reply(root(REPLY), &gift);
        if arrives {
            assert_eq!(r, Ok(Answered::Whole));
            assert!(w.has(BACK[0]));
            assert_eq!(w.s.answer(w.a), Some(Ok(0)));
        } else {
            // The caller is let go with what stopped the capability.
            assert_eq!(r, Ok(Answered::WithoutCapabilities));
            assert_eq!(w.s.answer(w.a), Some(Err(Error::NoRights)));
            assert!(!w.has(BACK[0]) && w.s.cap(gift[0].0).unwrap().is_some());
        }
        assert_eq!(w.s.held_by(w.reply), None);
        w.s.check().unwrap();
    }
}

/// Review finding C46-1: an address kept across a wait leads into the
/// CNode it was made for, or nowhere. A new CNode in the place of one
/// that is gone is not taken for it.
#[test]
fn a_name_does_not_lead_into_a_new_cnode_in_the_old_ones_place() {
    // A CNode of the waiting thread's own, with its endpoint capability
    // at 0 and something at 1; then the same place made again with
    // another cell's things in it.
    let home = root(FREE[0]);
    let begin = || {
        let mut w = world();
        w.s.retype(U, Kind::CNode, 0, &[home]).unwrap();
        let x = w.s.cap(home).unwrap().unwrap().obj;
        (w, x)
    };
    let replace = |w: &mut W, x: ObjId| {
        assert_eq!(w.s.delete(home, BIG), Ok(Progress::Done));
        w.s.retype(U, Kind::CNode, 0, &[home]).unwrap();
        // The new CNode sits where the old one did.
        assert_eq!(w.s.cap(home).unwrap().unwrap().obj, x);
        // Another cell's: its own badge, and a capability it holds.
        w.s.mint(root(EP), slot(x, 0), Rights::ALL, 3).unwrap();
        w.s.copy(root(MEMORY), slot(x, 1), Rights::READ).unwrap();
        w.s.check().unwrap();
    };

    // A queued caller.
    let (mut w, x) = begin();
    w.s.mint(root(EP), slot(x, 0), Rights::ALL, 1).unwrap();
    w.s.copy(root(SPACE), slot(x, 1), Rights::READ).unwrap();
    let a = w.a;
    let item = [(slot(x, 1), Give::Move)];
    assert_eq!(
        w.s.call(a, slot(x, 0), &item, &[slot(x, 2)], Accept::ANY, BIG),
        Ok(Progress::Done)
    );
    replace(&mut w, x);
    assert_eq!(w.recv(w.b), Ok(()));
    w.s.check().unwrap();
    // Not sent under the other cell's badge, and nothing of its given.
    assert_eq!(w.s.answer(w.a), Some(Err(Error::InvalidSlot)));
    assert!(matches!(w.s.wait_of(w.b), Some(Wait::Receiving { .. })));
    assert!(w.s.cap(slot(x, 1)).unwrap().is_some() && !w.has(OUT[0]));

    // A waiting receiver, receiving into its CNode.
    let (mut w, x) = begin();
    let b = w.b;
    w.s.recv(b, root(EP), root(REPLY), &[slot(x, 2)], Accept::ANY, BIG)
        .unwrap();
    replace(&mut w, x);
    assert_eq!(w.call(w.a, VIA_A, &[(GIFT, COPY)]), Ok(()));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(w.b), Some(Err(Error::InvalidSlot)));
    assert!(w.s.cap(slot(x, 2)).unwrap().is_none());
    assert!(matches!(w.s.wait_of(w.a), Some(Wait::Calling { .. })));

    // A caller's slot for the answer.
    let (mut w, x) = begin();
    let (a, via) = (w.a, w.at(VIA_A));
    w.s.call(a, via, &[], &[slot(x, 2)], Accept::ANY, BIG)
        .unwrap();
    w.recv(w.b).unwrap();
    replace(&mut w, x);
    let gift = [(w.at(GIFT), COPY)];
    assert_eq!(
        w.s.reply(root(REPLY), &gift),
        Ok(Answered::WithoutCapabilities)
    );
    assert_eq!(w.s.answer(w.a), Some(Err(Error::InvalidSlot)));
    assert!(w.s.cap(slot(x, 2)).unwrap().is_none());
    w.s.check().unwrap();
}

/// An error changes nothing. A send or call that has sent a receiver
/// away and then fails for a reason of its own says that it worked, and
/// meets the error when it is made again.
#[test]
fn a_call_that_cleared_the_queue_and_then_fails_reports_its_work() {
    for send in [false, true] {
        let mut w = world();
        w.s.retype(root(MEMORY), Kind::Reply, 0, &[root(FREE[1])])
            .unwrap();
        // B waits first, and then its slot is filled. C waits behind
        // it and takes copies only.
        w.recv(w.b).unwrap();
        let c = w.c;
        w.s.recv(
            c,
            root(EP),
            root(FREE[1]),
            &[root(FREE[0])],
            Accept::COPIES,
            BIG,
        )
        .unwrap();
        w.s.copy(root(SPACE), w.at(OUT[0]), Rights::READ).unwrap();
        let (a, via, gift) = (w.a, w.at(VIA_A), [(w.at(GIFT), Give::Move)]);
        let go = |s: &mut S| {
            if send {
                s.send_now(via, &gift, BIG)
            } else {
                s.call(a, via, &gift, &[], Accept::ANY, BIG)
            }
        };
        assert_eq!(go(&mut w.s), Ok(Progress::Preempted));
        w.s.check().unwrap();
        assert_eq!(w.s.answer(w.b), Some(Err(Error::OccupiedSlot)));
        assert_eq!(w.s.waiters(w.ep), 1);
        assert!(w.s.can_run(a) && w.has(GIFT));
        let after = w.s.clone();
        assert_eq!(go(&mut w.s), Err(Error::NotAccepted));
        assert!(w.s == after);
        assert!(matches!(w.s.wait_of(c), Some(Wait::Receiving { .. })));
    }
}

/// A revoke of an endpoint capability's copies does not destroy the
/// endpoint, so it stops nobody from waiting there: only a revoke of
/// the endpoint's memory does (review finding C50-4).
#[test]
fn a_revoke_of_an_endpoint_capability_stops_no_wait() {
    let mut w = world();
    assert_eq!(w.s.revoke(root(EP), 1), Ok(Progress::Preempted));
    assert_eq!(w.s.is_revoking(root(EP)), Ok(true));
    // Whichever caller still has its capability calls and waits, and
    // the server receives.
    let called = [(w.a, VIA_A), (w.c, VIA_C)]
        .into_iter()
        .filter(|(who, via)| w.call(*who, *via, &[]) == Ok(()))
        .count();
    assert_eq!(called, 1);
    assert_eq!(w.s.waiters(w.ep), 1);
    assert_eq!(w.recv(w.b), Ok(()));
    w.s.check().unwrap();
}

/// Kernel spec §8.1: a receive and a call take a deadline as `Wait`
/// does. A receive that only asks does not wait; one whose time comes
/// ends with `TimedOut` and its Reply object is free again; a caller
/// that waits is met whatever the deadline.
#[test]
fn a_receive_with_a_deadline_ends_when_its_timer_is_looked_at() {
    let own = |index: u16| SlotAddr { via: None, index };
    let mut w = world();
    for thread in [A, B, C] {
        w.s.set_root(root(thread), S::ROOT_CNODE_SLOT, BIG).unwrap();
    }
    let b = w.b;
    let caps = (own(EP), own(REPLY));
    let take = (&[][..], Accept::ANY);
    w.s.advance(100).unwrap();
    // Nobody to meet: asking does not wait, nor does a time that has
    // come; nothing holds the Reply object.
    assert_eq!(w.s.recv_until(b, caps, take, BIG, 0), Err(Error::NotReady));
    assert_eq!(
        w.s.recv_until(b, caps, take, BIG, 100),
        Err(Error::TimedOut)
    );
    assert_eq!(w.s.held_by(w.reply), None);
    assert!(w.s.can_run(b));
    // It waits until 500.
    assert_eq!(w.s.recv_until(b, caps, take, BIG, 500), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.deadline_of(b), Some(500));
    let core = w.s.timer_core(b).unwrap();
    assert_eq!(w.s.timer_of(core), Some(500));
    w.s.advance(499).unwrap();
    assert_eq!(w.s.expire(core), Ok(0));
    assert!(matches!(w.s.wait_of(b), Some(Wait::Receiving { .. })));
    w.s.advance(500).unwrap();
    assert_eq!(w.s.expire(core), Ok(1));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(b), Some(Err(Error::TimedOut)));
    assert!(w.s.can_run(b) && w.s.wait_of(b).is_none());
    assert_eq!((w.s.held_by(w.reply), w.s.deadline_of(b)), (None, None));
    assert_eq!(w.s.timer_of(core), None);
    // A caller that waits is met by a receive that only asks, and by
    // one whose time has come.
    for deadline in [0, 500] {
        let mut w = w.s.clone();
        let a = w.cap(root(A)).unwrap().unwrap().obj;
        assert_eq!(
            w.call_at(a, own(EP), &[], &[], Accept::ANY, BIG),
            Ok(Progress::Done)
        );
        assert_eq!(
            w.recv_until(b, caps, take, BIG, deadline),
            Ok(Progress::Done)
        );
        w.check().unwrap();
        assert_eq!(w.answer(b), Some(Ok(0)));
        assert_eq!(w.deadline_of(b), None);
    }
    // A wait that a caller ends has no deadline left.
    assert_eq!(w.s.recv_until(b, caps, take, BIG, 900), Ok(Progress::Done));
    let a = w.a;
    assert_eq!(
        w.s.call_at(a, own(EP), &[], &[], Accept::ANY, BIG),
        Ok(Progress::Done)
    );
    w.s.check().unwrap();
    assert_eq!((w.s.answer(b), w.s.deadline_of(b)), (Some(Ok(0)), None));
    assert_eq!(w.s.timer_of(core), None);
}

/// A call's deadline is for the whole call. In the queue, the caller
/// leaves it with its capabilities its own. Met by a server, the Reply
/// object lets it go, and the server's answer finds nobody: never the
/// caller again, nor another thread.
#[test]
fn a_call_with_a_deadline_ends_wherever_it_stands() {
    let own = |index: u16| SlotAddr { via: None, index };
    let start = || {
        let mut w = world();
        for thread in [A, B, C] {
            w.s.set_root(root(thread), S::ROOT_CNODE_SLOT, BIG).unwrap();
        }
        // The caller's capability and what it gives, in its root.
        w.s.mint(
            root(EP),
            root(FREE[0]),
            Rights::WRITE.union(Rights::GRANT),
            7,
        )
        .unwrap();
        w.s.copy(root(SPACE), root(FREE[1]), Rights::READ).unwrap();
        w.s.advance(100).unwrap();
        w
    };
    let via = own(FREE[0]);
    let gift = [(own(FREE[1]), Give::Move)];
    let none = (&[][..], Accept::ANY);

    // A call always waits; one whose time has come changes nothing.
    let mut w = start();
    let (a, b) = (w.a, w.b);
    let before = w.s.clone();
    assert_eq!(
        w.s.call_until(a, via, &gift, none, BIG, 0),
        Err(Error::BadArgument)
    );
    assert_eq!(
        w.s.call_until(a, via, &gift, none, BIG, 100),
        Err(Error::TimedOut)
    );
    assert!(w.s == before);

    // In the queue.
    assert_eq!(
        w.s.call_until(a, via, &gift, none, BIG, 400),
        Ok(Progress::Done)
    );
    w.s.check().unwrap();
    assert!(matches!(w.s.wait_of(a), Some(Wait::Calling { .. })));
    let core = w.s.timer_core(a).unwrap();
    assert_eq!(
        (w.s.deadline_of(a), w.s.timer_of(core)),
        (Some(400), Some(400))
    );
    w.s.advance(400).unwrap();
    assert_eq!(w.s.expire(core), Ok(1));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(a), Some(Err(Error::TimedOut)));
    assert_eq!(w.s.waiters(w.ep), 0);
    assert!(w.s.cap(root(FREE[1])).unwrap().is_some());
    // A receive afterwards meets nobody.
    assert_eq!(
        w.s.recv_until(b, (own(EP), own(REPLY)), (&[][..], Accept::ANY), BIG, 0),
        Err(Error::NotReady)
    );

    // Met by a server: the deadline stays on through the meeting.
    let mut w = start();
    let (a, b) = (w.a, w.b);
    assert_eq!(
        w.s.call_until(a, via, &[], none, BIG, 400),
        Ok(Progress::Done)
    );
    assert_eq!(
        w.s.recv_at(b, own(EP), own(REPLY), &[], Accept::ANY, BIG),
        Ok(Progress::Done)
    );
    w.s.check().unwrap();
    assert!(matches!(w.s.wait_of(a), Some(Wait::Answering { .. })));
    assert_eq!(
        (w.s.deadline_of(a), w.s.held_by(w.reply)),
        (Some(400), Some(a))
    );
    w.s.advance(400).unwrap();
    assert_eq!(w.s.expire(core), Ok(1));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(a), Some(Err(Error::TimedOut)));
    assert_eq!(w.s.held_by(w.reply), None);
    // The server answers late: there is nobody, and the caller, which
    // may wait elsewhere by now, is not touched.
    assert_eq!(
        w.s.call_until(a, via, &[], none, BIG, FOREVER),
        Ok(Progress::Done)
    );
    let waits = w.s.wait_of(a);
    assert_eq!(w.s.reply(root(REPLY), &[]), Err(Error::ReplyUsed));
    assert_eq!(w.s.wait_of(a), waits);
    w.s.check().unwrap();

    // The receiver waits first: the call is delivered at once and its
    // deadline is for the answer.
    let mut w = start();
    let (a, b) = (w.a, w.b);
    assert_eq!(
        w.s.recv_at(b, own(EP), own(REPLY), &[], Accept::ANY, BIG),
        Ok(Progress::Done)
    );
    assert_eq!(
        w.s.call_until(a, via, &[], none, BIG, 400),
        Ok(Progress::Done)
    );
    assert_eq!(
        (w.s.deadline_of(a), w.s.held_by(w.reply)),
        (Some(400), Some(a))
    );
    // An answer in time ends the deadline with the wait.
    assert_eq!(w.s.reply(root(REPLY), &[]), Ok(Answered::Whole));
    w.s.check().unwrap();
    assert_eq!((w.s.answer(a), w.s.deadline_of(a)), (Some(Ok(0)), None));
    assert_eq!(w.s.timer_of(core), None);
}

/// Kernel spec §6.1.3: a message with more words than registers hold
/// goes from a buffer into a buffer. A sender without one is refused;
/// a receiver without one is not handed the message, the sender has
/// the error and the receiver waits on; a caller that lost its buffer
/// in the queue is sent away when it is met; an answer the caller has
/// no buffer for is the caller's loss, never the server's.
#[test]
fn a_long_message_needs_a_buffer_at_both_ends() {
    let own = |index: u16| SlotAddr { via: None, index };
    let take = (&[][..], Accept::ANY);
    let start = || {
        let mut w = world();
        for thread in [A, B, C] {
            w.s.set_root(root(thread), S::ROOT_CNODE_SLOT, BIG).unwrap();
        }
        w.s.retype(U, Kind::Frame, 0, &FREE.map(root)).unwrap();
        w
    };
    let long = |s: &mut S, who: ObjId| s.call_with(who, own(EP), &[], take, BIG, (FOREVER, true));
    let recv = |s: &mut S, who: ObjId| s.recv_at(who, own(EP), own(REPLY), &[], Accept::ANY, BIG);
    let receiving = |s: &S, who: ObjId| matches!(s.wait_of(who), Some(Wait::Receiving { .. }));
    let refused = |mut s: S, call: &dyn Fn(&mut S) -> Result<Progress, Error>, want: Error| {
        let before = s.clone();
        assert_eq!(call(&mut s), Err(want));
        assert!(s == before, "a refused call changed something");
    };

    // The sender's end, for a call and for a send.
    let w = start();
    let (a, b) = (w.a, w.b);
    refused(w.s.clone(), &|s| long(s, a), Error::NotConfigured);
    refused(
        w.s.clone(),
        &|s| s.send_from((Some(a), true), root(EP), &[], BIG),
        Error::NotConfigured,
    );

    // A receiver that waits without a buffer is not handed it.
    let mut w = start();
    w.s.set_buffer(root(A), root(FREE[0])).unwrap();
    assert_eq!(recv(&mut w.s, b), Ok(Progress::Done));
    refused(w.s.clone(), &|s| long(s, a), Error::NotAccepted);
    refused(
        w.s.clone(),
        &|s| s.send_from((Some(a), true), root(EP), &[], BIG),
        Error::NotAccepted,
    );
    assert!(receiving(&w.s, b));
    // A short one it takes.
    let mut short = w.s.clone();
    assert_eq!(
        short.send_from((None, false), root(EP), &[], BIG),
        Ok(Progress::Done)
    );
    // With a buffer it takes the long one: setting it ended its wait.
    w.s.set_buffer(root(B), root(FREE[1])).unwrap();
    assert_eq!(w.s.answer(b), Some(Err(Error::Cancelled)));
    assert_eq!(recv(&mut w.s, b), Ok(Progress::Done));
    assert_eq!(long(&mut w.s, a), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(b), Some(Ok(0)));
    assert_eq!(w.s.held_by(w.reply), Some(a));

    // The answer. A server without a buffer has no long answer to
    // give, and the caller is still held.
    let mut gone = w.s.clone();
    assert_eq!(gone.revoke(root(FREE[1]), BIG), Ok(Progress::Done));
    refused(
        gone,
        &|s| {
            s.reply_from(Some(b), root(REPLY), &[])
                .map(|_| Progress::Done)
        },
        Error::NotConfigured,
    );
    // A caller without one is let go with the error, and takes no
    // capability either.
    let mut lost = w.s.clone();
    assert_eq!(lost.revoke(root(FREE[0]), BIG), Ok(Progress::Done));
    assert!(matches!(lost.wait_of(a), Some(Wait::Answering { .. })));
    assert_eq!(
        lost.reply_from(
            Some(b),
            root(REPLY),
            &[(root(SPACE), Give::Copy(Rights::READ))]
        ),
        Ok(Answered::WithoutCapabilities)
    );
    lost.check().unwrap();
    assert_eq!(lost.answer(a), Some(Err(Error::NotAccepted)));
    assert_eq!(lost.held_by(w.reply), None);
    // With both it is whole.
    assert_eq!(
        w.s.reply_from(Some(b), root(REPLY), &[]),
        Ok(Answered::Whole)
    );
    assert_eq!(w.s.answer(a), Some(Ok(0)));
    w.s.check().unwrap();

    // In the queue. The caller keeps its place when its buffer goes,
    // and is sent away when a receiver meets it.
    let mut w = start();
    w.s.set_buffer(root(A), root(FREE[0])).unwrap();
    w.s.set_buffer(root(B), root(FREE[1])).unwrap();
    assert_eq!(long(&mut w.s, a), Ok(Progress::Done));
    let mut lost = w.s.clone();
    assert_eq!(lost.revoke(root(FREE[0]), BIG), Ok(Progress::Done));
    assert!(matches!(
        lost.wait_of(a),
        Some(Wait::Calling { long: true, .. })
    ));
    assert_eq!(recv(&mut lost, b), Ok(Progress::Done));
    lost.check().unwrap();
    assert_eq!(lost.answer(a), Some(Err(Error::NotConfigured)));
    assert!(receiving(&lost, b));
    // A receiver without a buffer sends it away too, and waits.
    let mut none = w.s.clone();
    assert_eq!(none.revoke(root(FREE[1]), BIG), Ok(Progress::Done));
    assert_eq!(recv(&mut none, b), Ok(Progress::Done));
    none.check().unwrap();
    assert_eq!(none.answer(a), Some(Err(Error::NotAccepted)));
    assert!(receiving(&none, b));
    // Each caller sent away is a unit of the receiver's budget.
    let mut none = w.s.clone();
    assert_eq!(none.revoke(root(FREE[1]), BIG), Ok(Progress::Done));
    assert_eq!(
        none.recv_at(b, own(EP), own(REPLY), &[], Accept::ANY, 0),
        Ok(Progress::Preempted)
    );
    assert!(matches!(none.wait_of(a), Some(Wait::Calling { .. })));
    // With both, it is met.
    assert_eq!(recv(&mut w.s, b), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(b), Some(Ok(0)));
    assert_eq!(w.s.held_by(w.reply), Some(a));
}

/// A fault is reported as a call the kernel makes for the thread
/// (kernel spec §4.3a): through the capability its fault address
/// names, with that capability's badge; no end of the wait leaves
/// the thread an answer; with nobody to hear, the thread stops.
#[test]
fn a_fault_waits_like_a_call_and_ends_without_an_answer() {
    let own = |index: u16| SlotAddr { via: None, index };
    let start = || {
        let mut w = world();
        for thread in [A, B, C] {
            w.s.set_root(root(thread), S::ROOT_CNODE_SLOT, BIG).unwrap();
        }
        // Capabilities to send with and no more, badged 9 and 3.
        w.s.mint(root(EP), root(FREE[0]), Rights::WRITE, 9).unwrap();
        w.s.mint(root(EP), root(FREE[1]), Rights::WRITE, 3).unwrap();
        w
    };
    let recv = |s: &mut S, who: ObjId| s.recv_at(who, own(EP), own(REPLY), &[], Accept::ANY, BIG);
    let fault_wait = |s: &S, who: ObjId| match s.wait_of(who) {
        Some(Wait::Calling { fault, .. }) => Some((false, fault)),
        Some(Wait::Answering { fault, .. }) => Some((true, fault)),
        _ => None,
    };
    // Ready to run again, with nothing to be told.
    let goes_on = |s: &S, who: ObjId| {
        s.check().unwrap();
        s.wait_of(who).is_none() && s.answer(who).is_none() && s.can_run(who)
    };

    // Nowhere to report it: the thread stops and the fault is counted.
    let mut w = start();
    let (a, b, c) = (w.a, w.b, w.c);
    // A slot of the root CNode with nothing in it.
    let new = (2..16u16)
        .find(|i| w.s.cap(root(*i)).unwrap().is_none())
        .unwrap();
    assert_eq!(w.s.faulted(a, BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    assert!(!w.s.can_run(a) && w.s.wait_of(a).is_none() && w.s.answer(a).is_none());
    assert_eq!(w.s.faults_of(a), Some((false, 1)));
    // A thread that cannot run has no fault.
    let before = w.s.clone();
    assert_eq!(w.s.faulted(a, BIG), Err(Error::NotConfigured));
    assert!(w.s == before);
    w.s.resume(root(A)).unwrap();

    // Setting it needs the write right on the thread, and a capability
    // to an endpoint with the write right.
    w.s.copy(root(A), root(new), Rights::READ).unwrap();
    assert_eq!(
        w.s.set_fault_endpoint(root(new), Some(root(FREE[0])), BIG),
        Err(Error::NoRights)
    );
    w.s.delete(root(new), BIG).unwrap();
    let to = Some(root(new));
    let set = |s: &mut S, at| s.set_fault_endpoint(root(A), at, BIG);
    assert_eq!(set(&mut w.s, to), Err(Error::EmptySlot));
    assert_eq!(set(&mut w.s, Some(root(SPACE))), Err(Error::WrongKind));
    w.s.copy(root(EP), root(new), Rights::READ).unwrap();
    assert_eq!(set(&mut w.s, to), Err(Error::NoRights));
    w.s.delete(root(new), BIG).unwrap();
    assert_eq!(w.s.fault_endpoint(a), None);

    // With an endpoint and nobody receiving, the thread waits in the
    // queue; the handler that comes has the badge of the capability
    // it was set from, and holds the thread.
    assert_eq!(set(&mut w.s, Some(root(FREE[0]))), Ok(Progress::Done));
    assert_eq!(w.s.fault_endpoint(a), Some(w.ep));
    assert_eq!(w.s.faulted(a, BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(fault_wait(&w.s, a), Some((false, true)));
    assert_eq!(w.s.answer(a), None);
    assert_eq!(w.s.faults_of(a).unwrap().1, 2);
    let queued = w.s.clone();
    assert_eq!(recv(&mut w.s, b), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.answer(b), Some(Ok(9)));
    assert_eq!(w.s.held_by(w.reply), Some(a));
    assert_eq!(fault_wait(&w.s, a), Some((true, true)));
    let held = w.s.clone();
    // The answer lets it go on and gives it nothing: a capability
    // sent with it stays where it was, and the handler is told.
    let gift = slot(w.bx, GIFT);
    assert_eq!(
        w.s.reply(root(REPLY), &[(gift, COPY)]),
        Ok(Answered::WithoutCapabilities)
    );
    assert!(goes_on(&w.s, a));
    assert_eq!(w.s.held_by(w.reply), None);
    assert!(BACK.iter().all(|i| !w.has(*i)));
    let mut plain = held.clone();
    assert_eq!(plain.reply(root(REPLY), &[]), Ok(Answered::Whole));
    assert!(goes_on(&plain, a));

    // The handler first: the fault meets it at once. Another thread's
    // fault through another capability has that one's badge, whoever
    // serves the endpoint.
    let mut s = start().s;
    s.set_fault_endpoint(root(C), Some(root(FREE[1])), BIG)
        .unwrap();
    assert_eq!(recv(&mut s, b), Ok(Progress::Done));
    assert_eq!(s.faulted(c, BIG), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.answer(b), Some(Ok(3)));
    assert_eq!(fault_wait(&s, c), Some((true, true)));

    // Everything else that ends the wait lets the thread go on with
    // nothing told to it, from the queue and from the Reply object.
    type End = fn(&mut S) -> Result<(), Error>;
    let ends: [End; 4] = [
        |s| s.set_root(root(A), S::ROOT_CNODE_SLOT, BIG).map(|_| ()),
        |s| s.set_space(root(A), root(SPACE)),
        |s| s.revoke(root(MEMORY), BIG).map(|_| ()),
        |s| s.revoke(root(EP), BIG).map(|_| ()),
    ];
    for (n, end) in ends.iter().enumerate() {
        for from in [&queued, &held] {
            let mut s = from.clone();
            end(&mut s).unwrap();
            // A revoke of the handler's own copies takes the thread's
            // and leaves the endpoint: what waits to be heard goes on,
            // and what a handler holds is still its to answer.
            if n == 3 && from == &held {
                s.check().unwrap();
                assert_eq!(fault_wait(&s, a), Some((true, true)));
                assert_eq!(s.fault_endpoint(a), None);
                assert_eq!(s.reply(root(REPLY), &[]), Ok(Answered::Whole));
            }
            assert!(goes_on(&s, a), "end {n}");
        }
    }
    // After that revoke nobody hears of the next fault, whatever the
    // thread runs has in its CNode: it stops, and is counted.
    let mut s = queued.clone();
    s.revoke(root(EP), BIG).unwrap();
    s.mint(root(EP), root(FREE[0]), Rights::WRITE, 9).unwrap();
    assert_eq!(recv(&mut s, b), Ok(Progress::Done));
    assert_eq!(s.faulted(a, BIG), Ok(Progress::Done));
    assert!(!s.can_run(a) && s.wait_of(a).is_none());
    assert_eq!(s.faults_of(a), Some((false, 3)));
    assert!(matches!(s.wait_of(b), Some(Wait::Receiving { .. })));
    // The capability it was set from is gone, and the thread's CNode is
    // another, or there is none: the fault is heard all the same. What
    // runs in the thread needs no capability to its handler (C-F-5).
    let mut s = queued.clone();
    s.delete(root(FREE[0]), BIG).unwrap();
    assert_eq!(fault_wait(&s, a), Some((false, true)));
    while s.set_root(root(A), root(BOX), BIG) != Ok(Progress::Done) {}
    assert!(goes_on(&s, a));
    assert_eq!(s.faulted(a, BIG), Ok(Progress::Done));
    assert_eq!(recv(&mut s, b), Ok(Progress::Done));
    assert_eq!(s.answer(b), Some(Ok(9)));
    let mut rootless = world().s;
    rootless
        .set_fault_endpoint(root(C), Some(root(EP)), BIG)
        .unwrap();
    assert_eq!(rootless.faulted(c, BIG), Ok(Progress::Done));
    rootless.check().unwrap();
    assert_eq!(fault_wait(&rootless, c), Some((false, true)));
    // Another endpoint, or none: what waits to be heard is reported
    // afresh, and what a handler holds stays with it. A call the thread
    // waits in is not touched.
    for at in [None, Some(root(FREE[1]))] {
        let mut s = queued.clone();
        assert_eq!(set(&mut s, at), Ok(Progress::Done));
        assert!(goes_on(&s, a));
        let mut s = held.clone();
        assert_eq!(set(&mut s, at), Ok(Progress::Done));
        s.check().unwrap();
        assert_eq!(fault_wait(&s, a), Some((true, true)));
        let mut s = start().s;
        s.call_at(a, own(FREE[1]), &[], &[], Accept::ANY, BIG)
            .unwrap();
        let waits = s.wait_of(a);
        assert_eq!(set(&mut s, Some(root(FREE[0]))), Ok(Progress::Done));
        assert_eq!(set(&mut s, at), Ok(Progress::Done));
        assert!(waits.is_some() && s.wait_of(a) == waits);
    }
    // Suspended while it waits: it waits no more and does not run.
    for from in [&queued, &held] {
        let mut s = from.clone();
        s.suspend(root(A)).unwrap();
        s.check().unwrap();
        assert!(s.wait_of(a).is_none() && s.answer(a).is_none() && !s.can_run(a));
    }
}

/// A thread can hold the last capability to its fault endpoint, with
/// threads waiting there. Whatever empties that slot wakes them a step
/// at a time: another choice, the thread's deletion, and a revoke of the
/// endpoint's memory.
#[test]
fn a_thread_with_the_last_capability_to_its_fault_endpoint_goes_in_steps() {
    let mut w = world();
    let (a, b, c) = (w.a, w.b, w.c);
    for thread in [B, C] {
        w.s.set_root(root(thread), S::ROOT_CNODE_SLOT, BIG).unwrap();
    }
    w.s.set_fault_endpoint(root(A), Some(root(EP)), BIG)
        .unwrap();
    for who in [b, c] {
        let at = |index: u16| SlotAddr { via: None, index };
        w.s.call_at(who, at(EP), &[], &[], Accept::ANY, BIG)
            .unwrap();
    }
    // The three badged ones and the endpoint's own.
    for at in [w.at(VIA_A), w.at(VIA_C), root(EP)] {
        w.s.delete(at, BIG).unwrap();
    }
    w.s.check().unwrap();
    assert_eq!(w.s.fault_endpoint(a), Some(w.ep));
    assert_eq!(w.s.waiters(w.ep), 2);
    let waiting = |s: &S| [b, c].iter().filter(|t| s.wait_of(**t).is_some()).count();

    // Another choice: refused as long as it is preempted, and it has
    // then changed nothing but what is on its way out.
    let mut s = w.s.clone();
    let mut turns = 0;
    while s.set_fault_endpoint(root(A), None, 1) == Ok(Progress::Preempted) {
        s.check().unwrap();
        assert_eq!(s.fault_endpoint(a), None);
        turns += 1;
    }
    s.check().unwrap();
    // A step to begin, one for each thread, one to end.
    assert_eq!((turns, waiting(&s)), (4, 0));
    // In the middle of it a fault of the thread's is heard by nobody.
    let mut s = w.s.clone();
    assert_eq!(
        s.set_fault_endpoint(root(A), None, 1),
        Ok(Progress::Preempted)
    );
    assert_eq!(s.faulted(a, BIG), Ok(Progress::Done));
    s.check().unwrap();
    assert!(!s.can_run(a) && s.wait_of(a).is_none());

    // The thread's last capability, and the memory of the endpoint. The
    // first sets the endpoint aside, which is not of the thread's
    // memory: the second, made after it, wakes who waits there.
    type End = fn(&mut S) -> Result<Progress, Error>;
    let ends: [End; 2] = [|s| s.delete(root(A), 1), |s| s.revoke(root(MEMORY), 1)];
    for (n, end) in ends.iter().enumerate() {
        let mut s = w.s.clone();
        let mut turns = 0;
        while end(&mut s) == Ok(Progress::Preempted) {
            s.check().unwrap();
            turns += 1;
            assert!(turns < 40, "end {n}");
        }
        s.check().unwrap();
        assert!(turns > 2, "end {n}");
        assert_eq!(s.fault_endpoint(a), None);
        assert_eq!(waiting(&s), if n == 0 { 2 } else { 0 });
        s.revoke(root(MEMORY), BIG).unwrap();
        s.check().unwrap();
        assert_eq!(waiting(&s), 0);
    }
}

/// A thread that receives also listens to its bound notification
/// (kernel spec §6.3a): bits there are its answer before any caller;
/// while it waits it has the notification's one place, and a signal
/// ends the receive with the bits and frees its Reply object; every
/// other end of the receive frees the place; unbinding while it waits
/// is one step and leaves it receiving.
#[test]
fn a_receiver_listens_to_its_bound_notification() {
    let own = |index: u16| SlotAddr { via: None, index };
    let (bell, ring) = (FREE[0], FREE[1]);
    let start = || {
        let mut w = world();
        for thread in [A, B, C] {
            w.s.set_root(root(thread), S::ROOT_CNODE_SLOT, BIG).unwrap();
        }
        w.s.retype(root(MEMORY), Kind::Notification, 0, &[root(bell)])
            .unwrap();
        // To signal with: bit 2.
        w.s.mint(root(bell), root(ring), Rights::WRITE, 4).unwrap();
        w.s.bind_notification(root(B), Some(root(bell))).unwrap();
        w.s.check().unwrap();
        w
    };
    let recv = |s: &mut S, who: ObjId| s.recv_at(who, own(EP), own(REPLY), &[], Accept::ANY, BIG);
    let listens = |s: &S, who: ObjId| match s.wait_of(who) {
        Some(Wait::Receiving { also, .. }) => Some(also.map(|n| n.0)),
        _ => None,
    };
    let w = start();
    let (a, b) = (w.a, w.b);
    let n = w.s.cap(root(bell)).unwrap().unwrap().obj;
    assert_eq!(w.s.bound_of(b), Some(n));

    // Bits that are there are the answer, though a caller waits: the
    // caller still waits, the Reply object is free.
    let mut s = w.s.clone();
    s.call_at(a, own(EP), &[], &[], Accept::ANY, BIG).unwrap();
    s.signal(root(ring)).unwrap();
    assert_eq!(recv(&mut s, b), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.answer(b), Some(Ok(4)));
    assert!(s.wait_of(b).is_none() && s.bits_of(n) == 0 && s.held_by(w.reply).is_none());
    assert!(matches!(s.wait_of(a), Some(Wait::Calling { .. })));
    // The next receive meets the caller, though a bit was set again
    // meanwhile: whoever signals before every receive does not keep
    // the callers out (review finding C-N-3). The bit waits.
    assert!(s.heard_last(b));
    let again = s.clone();
    assert_eq!(s.signal(root(ring)), Ok(Signalled::Kept));
    assert_eq!(s.bound_bits(b), 4);
    assert_eq!(recv(&mut s, b), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.held_by(w.reply), Some(a));
    assert!(s.bits_of(n) == 4 && !s.heard_last(b));
    // With nobody to meet the bits answer, as often as they come.
    let mut s = again;
    s.suspend(root(A)).unwrap();
    for _ in 0..3 {
        assert_eq!(s.signal(root(ring)), Ok(Signalled::Kept));
        assert_eq!(recv(&mut s, b), Ok(Progress::Done));
        s.check().unwrap();
        assert_eq!(s.answer(b), Some(Ok(4)));
        assert!(s.bits_of(n) == 0 && s.heard_last(b) && s.wait_of(b).is_none());
    }
    // And a receive that comes to wait has no turn to give.
    assert_eq!(recv(&mut s, b), Ok(Progress::Done));
    assert!(!s.heard_last(b) && s.waiter_of(n) == Some(b));

    // It waits: the notification holds it, and a signal ends the
    // receive with the bits and nothing of a message.
    let mut s = w.s.clone();
    assert_eq!(recv(&mut s, b), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(listens(&s, b), Some(Some(n)));
    assert_eq!(s.waiter_of(n), Some(b));
    let waiting = s.clone();
    assert_eq!(s.signal(root(ring)), Ok(Signalled::Woke(b)));
    s.check().unwrap();
    assert_eq!(s.answer(b), Some(Ok(4)));
    assert!(s.wait_of(b).is_none() && s.waiter_of(n).is_none() && s.bits_of(n) == 0);
    assert!(s.held_by(w.reply).is_none() && s.waiters(w.ep) == 0 && s.can_run(b));

    // A caller meets it instead: the place is free, and a signal then
    // is kept for the next receive.
    let mut s = waiting.clone();
    s.call_at(a, own(EP), &[], &[], Accept::ANY, BIG).unwrap();
    s.check().unwrap();
    assert!(s.waiter_of(n).is_none() && s.held_by(w.reply) == Some(a));
    assert_eq!(s.signal(root(ring)), Ok(Signalled::Kept));
    assert_eq!(s.bits_of(n), 4);

    // A message sent without a call: the same.
    let mut s = waiting.clone();
    s.send_now(w.at(VIA_A), &[], BIG).unwrap();
    s.check().unwrap();
    assert!(s.waiter_of(n).is_none() && s.wait_of(b).is_none());

    // Unbound while it waits: one step, it still receives, and a
    // signal is not its business.
    let mut s = waiting.clone();
    s.bind_notification(root(B), None).unwrap();
    s.check().unwrap();
    assert_eq!(listens(&s, b), Some(None));
    assert!(s.waiter_of(n).is_none() && s.bound_of(b).is_none());
    assert_eq!(s.signal(root(ring)), Ok(Signalled::Kept));
    assert_eq!(listens(&s, b), Some(None));

    // Suspended, or its root set again: the place is free, and it is
    // bound still.
    let mut s = waiting.clone();
    s.suspend(root(B)).unwrap();
    s.check().unwrap();
    assert!(s.waiter_of(n).is_none() && s.bound_of(b) == Some(n));
    let mut s = waiting.clone();
    s.set_root(root(B), S::ROOT_CNODE_SLOT, BIG).unwrap();
    s.check().unwrap();
    assert!(s.waiter_of(n).is_none() && s.bound_of(b) == Some(n));

    // What runs in the thread needs no capability to its notification,
    // and nothing it does to its CNode, or to have none, stops it
    // hearing: the thread's own is not in reach of any address.
    let mut s = waiting.clone();
    s.mint(root(bell), w.at(SPARE), Rights::WRITE, 8).unwrap();
    s.delete(root(ring), BIG).unwrap();
    s.delete(root(bell), BIG).unwrap();
    s.check().unwrap();
    assert_eq!(listens(&s, b), Some(Some(n)));
    assert_eq!(s.signal(w.at(SPARE)), Ok(Signalled::Woke(b)));
    s.check().unwrap();
    assert_eq!(s.answer(b), Some(Ok(8)));
    // The last capability of all is the thread's own: it goes with the
    // thread, and the notification with it.
    s.delete(w.at(SPARE), BIG).unwrap();
    assert_eq!(s.caps_to(n), 1);
    let mut alone = s.clone();
    alone.bind_notification(root(B), None).unwrap();
    alone.check().unwrap();
    assert!(alone.obj_view(n).unwrap().caps == 0 && alone.bound_of(b).is_none());
    s.delete(root(B), BIG).unwrap();
    s.check().unwrap();
    assert_eq!(s.obj_view(n).unwrap().caps, 0);

    // A revoke of the one the thread's was copied from takes it: a
    // receive that listens there is told, one made after listens to
    // nothing, and a call the thread waits in is not touched.
    let mut s = waiting.clone();
    s.revoke(root(bell), BIG).unwrap();
    s.check().unwrap();
    assert_eq!(s.answer(b), Some(Err(Error::PeerGone)));
    assert!(s.wait_of(b).is_none() && s.held_by(w.reply).is_none());
    assert!(s.bound_of(b).is_none() && s.waiter_of(n).is_none());
    assert_eq!(recv(&mut s, b), Ok(Progress::Done));
    assert_eq!(listens(&s, b), Some(None));
    let mut s = w.s.clone();
    s.call_at(b, own(EP), &[], &[], Accept::ANY, BIG).unwrap();
    let calls = s.wait_of(b);
    s.revoke(root(bell), BIG).unwrap();
    s.check().unwrap();
    assert!(calls.is_some() && s.wait_of(b) == calls && s.bound_of(b).is_none());
    // Its memory taken back: the same.
    let mut s = waiting.clone();
    s.revoke(root(MEMORY), BIG).unwrap();
    s.check().unwrap();
    assert!(s.wait_of(b).is_none() && s.bound_of(b).is_none());

    // Another choice while it waits: the place is free, the receive
    // goes on and listens to neither; the next follows the new choice.
    let mut s = waiting.clone();
    s.retype(root(MEMORY), Kind::Notification, 0, &[w.at(SPARE)])
        .unwrap();
    let other = s.cap(w.at(SPARE)).unwrap().unwrap().obj;
    s.bind_notification(root(B), Some(w.at(SPARE))).unwrap();
    s.check().unwrap();
    assert_eq!(listens(&s, b), Some(None));
    assert!(s.waiter_of(n).is_none() && s.bound_of(b) == Some(other));

    // What is named is judged when it is named: nothing there, no
    // notification, no right to wait, no right on the thread. The
    // earlier choice stands and the receive still listens.
    let empty = (12..16u16)
        .find(|i| w.s.cap(root(*i)).unwrap().is_none())
        .unwrap();
    for (at, want) in [
        (empty, Error::EmptySlot),
        (SPACE, Error::WrongKind),
        (ring, Error::NoRights),
    ] {
        let mut s = waiting.clone();
        assert_eq!(s.bind_notification(root(B), Some(root(at))), Err(want));
        assert!(s == waiting, "{want:?}");
    }
    let mut s = waiting.clone();
    s.copy(root(B), w.at(SPARE), Rights::READ).unwrap();
    for at in [None, Some(root(bell))] {
        assert_eq!(s.bind_notification(w.at(SPARE), at), Err(Error::NoRights));
    }
    assert_eq!(listens(&s, b), Some(Some(n)));

    // Another thread in the place: the receive is refused and has
    // changed nothing.
    let mut s = w.s.clone();
    s.wait_at(a, own(bell)).unwrap();
    let before = s.clone();
    assert_eq!(recv(&mut s, b), Err(Error::AlreadyBound));
    assert!(s == before);
    // A waiter there that can no longer be served does not keep the
    // place from the receiver.
    let mut s = w.s.clone();
    s.copy(root(bell), w.at(SPARE), Rights::READ).unwrap();
    s.wait_on(a, w.at(SPARE)).unwrap();
    s.delete(w.at(SPARE), BIG).unwrap();
    assert_eq!(recv(&mut s, b), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.waiter_of(n), Some(b));
    assert_eq!(s.answer(a), Some(Err(Error::EmptySlot)));
    // And the other way: the receiver has the place for as long as it
    // listens.
    let mut s = waiting.clone();
    assert_eq!(s.wait_at(a, own(bell)), Err(Error::AlreadyBound));
    assert!(s == waiting);
}

/// A server with no SchedContext runs on its caller's (kernel spec
/// §6.2): lent at the meeting, back when the Reply object lets the
/// caller go, however that comes about.
#[test]
fn a_passive_server_runs_on_its_callers_time() {
    let time = |w: &W, i: u16| w.s.cap(w.at(i)).unwrap().unwrap().obj;
    let start = || {
        let mut w = world();
        // B waits to receive, and then has its time taken: passive.
        w.recv(w.b).unwrap();
        w.s.unbind_sched(w.at(1)).unwrap();
        w.s.check().unwrap();
        w
    };
    let w = start();
    let (a, b, c) = (w.a, w.b, w.c);
    let (ta, tb, tc) = (time(&w, 0), time(&w, 1), time(&w, 2));
    assert!(w.s.sched_of(b).is_none() && w.s.sched_of(a) == Some(ta));

    // The call meets it: the caller's time is the server's, which can
    // run; the caller has none and waits.
    let mut met = start();
    met.call(a, VIA_A, &[]).unwrap();
    met.s.check().unwrap();
    assert_eq!((met.s.sched_of(a), met.s.sched_of(b)), (None, Some(ta)));
    assert_eq!(met.s.lent_of(ta), Some((1, w.reply)));
    assert_eq!(met.s.lent_through(w.reply), Some((ta, None)));
    assert!(met.s.can_run(b) && !met.s.can_run(a));

    // The lender's deadline is kept on the core the lent time was on
    // at the lending, and stays when the time is moved: the thread
    // that has it runs on where it ran, and the timer that ends the
    // call must fire there. It follows only when another core takes
    // that thread (the joined model; review finding C-L-1).
    let mut s = met.s.clone();
    assert_eq!(s.timer_core(a), Some(0));
    s.configure_sched_on(S::sched_control_slot(), w.at(0), true, 2)
        .unwrap();
    s.check().unwrap();
    assert_eq!((s.home_of(b), s.timer_core(a)), (Some(2), Some(0)));

    // The answer brings it back.
    let mut s = met.s.clone();
    s.reply(root(REPLY), &[]).unwrap();
    s.check().unwrap();
    assert_eq!((s.sched_of(a), s.sched_of(b)), (Some(ta), None));
    assert!(s.lent_of(ta).is_none() && s.lent_through(w.reply).is_none());
    assert!(s.can_run(a) && !s.can_run(b));

    // So does every other end of the call: the caller suspended, the
    // Reply object's last capability gone, the caller's deadline.
    let mut s = met.s.clone();
    s.suspend(root(A)).unwrap();
    s.check().unwrap();
    assert_eq!((s.sched_of(a), s.sched_of(b)), (Some(ta), None));
    let mut s = met.s.clone();
    s.delete(root(REPLY), BIG).unwrap();
    s.check().unwrap();
    assert_eq!((s.sched_of(a), s.sched_of(b)), (Some(ta), None));
    assert_eq!(s.answer(a), Some(Err(Error::PeerGone)));

    // The server answers and receives again, as `ReplyRecv` does: a
    // caller that waits meanwhile is met, and lends in its turn.
    // A thread that lacks only time may make that receive.
    let mut q = met.s.clone();
    q.call(c, slot(w.bx, VIA_C), &[], &[], Accept::ANY, BIG)
        .unwrap();
    q.reply(root(REPLY), &[]).unwrap();
    assert_eq!((q.sched_of(a), q.sched_of(b)), (Some(ta), None));
    q.recv(b, root(EP), root(REPLY), &[], Accept::ANY, BIG)
        .unwrap();
    q.check().unwrap();
    assert_eq!((q.sched_of(c), q.sched_of(b)), (None, Some(tc)));
    assert_eq!(q.lent_of(tc), Some((1, w.reply)));
    // With nobody to meet it waits, passive as before.
    let mut q = met.s.clone();
    q.reply(root(REPLY), &[]).unwrap();
    q.recv(b, root(EP), root(REPLY), &[], Accept::ANY, BIG)
        .unwrap();
    q.check().unwrap();
    assert!(q.sched_of(b).is_none() && q.waiters(w.ep) == 1);

    // A server with time of its own keeps to it.
    let mut own = world();
    own.recv(b).unwrap();
    own.call(a, VIA_A, &[]).unwrap();
    assert_eq!((own.s.sched_of(a), own.s.sched_of(b)), (Some(ta), Some(tb)));
    assert!(own.s.lent_of(ta).is_none());

    // A message sent without a call lends nothing.
    let mut s = start().s;
    s.send_now(w.at(VIA_A), &[], BIG).unwrap();
    s.check().unwrap();
    assert!(s.sched_of(b).is_none() && s.sched_of(a) == Some(ta));

    // Unbinding the lent SchedContext ends the lender's call, and
    // takes it from the lender too: nobody has it.
    let mut s = met.s.clone();
    s.unbind_sched(w.at(0)).unwrap();
    s.check().unwrap();
    assert_eq!((s.sched_of(a), s.sched_of(b)), (None, None));
    assert_eq!(s.answer(a), Some(Err(Error::Cancelled)));
    assert!(s.lent_of(ta).is_none() && s.held_by(w.reply).is_none());
    // And so does its last capability going.
    let mut s = met.s.clone();
    s.delete(w.at(0), BIG).unwrap();
    s.check().unwrap();
    assert_eq!(s.answer(a), Some(Err(Error::Cancelled)));
    assert!(s.sched_of(b).is_none());

    // While it is lent it is bound to nobody else, and the caller
    // that lent it is given no other.
    let mut s = met.s.clone();
    assert_eq!(s.unbind_sched(w.at(2)), Ok(()));
    assert_eq!(s.bind_sched(root(A), w.at(2)), Err(Error::AlreadyMapped));
    assert_eq!(s.bind_sched(root(C), w.at(0)), Err(Error::AlreadyMapped));
    s.check().unwrap();

    // The server gone with the time: it is bound to nobody, and the
    // caller's own end of the call still brings it back.
    let mut s = met.s.clone();
    s.delete(root(B), BIG).unwrap();
    s.check().unwrap();
    assert_eq!(s.lent_of(ta), Some((1, w.reply)));
    s.unbind_sched(w.at(2)).unwrap();
    assert_eq!(s.bind_sched(root(C), w.at(0)), Err(Error::AlreadyMapped));
    assert_eq!(s.bind_sched(root(C), w.at(2)), Ok(()));
    s.suspend(root(A)).unwrap();
    s.check().unwrap();
    assert_eq!(s.sched_of(a), Some(ta));
}

/// A passive server that calls another lends the time on: the chain
/// is a stack through the Reply objects, and any of them letting its
/// caller go brings the time back to that caller at once.
#[test]
fn lent_time_goes_down_a_chain_of_servers_and_comes_back() {
    let (door, card) = (FREE[0], FREE[1]);
    let mut w = world();
    let (a, b, c) = (w.a, w.b, w.c);
    w.s.retype(root(MEMORY), Kind::Endpoint, 0, &[root(door)])
        .unwrap();
    w.s.retype(root(MEMORY), Kind::Reply, 0, &[root(card)])
        .unwrap();
    let inner = w.s.cap(root(card)).unwrap().unwrap().obj;
    let tc = w.s.cap(w.at(2)).unwrap().unwrap().obj;
    // B receives at the first endpoint and A at the second; both
    // are then passive. C calls B, and B calls A.
    w.recv(b).unwrap();
    w.s.recv(a, root(door), root(card), &[], Accept::ANY, BIG)
        .unwrap();
    w.s.unbind_sched(w.at(0)).unwrap();
    w.s.unbind_sched(w.at(1)).unwrap();
    w.call(c, VIA_C, &[]).unwrap();
    assert_eq!(w.s.sched_of(b), Some(tc));
    w.s.call(b, root(door), &[], &[], Accept::ANY, BIG).unwrap();
    w.s.check().unwrap();
    let has = |s: &S| [a, b, c].map(|t| s.sched_of(t).is_some());
    assert_eq!(has(&w.s), [true, false, false]);
    assert_eq!(w.s.lent_of(tc), Some((2, inner)));
    assert_eq!(w.s.lent_through(w.reply), Some((tc, None)));
    assert_eq!(w.s.lent_through(inner), Some((tc, Some(w.reply))));

    // Answered in order, it goes back a step at a time.
    let mut s = w.s.clone();
    s.reply(root(card), &[]).unwrap();
    s.check().unwrap();
    assert_eq!(has(&s), [false, true, false]);
    assert_eq!(s.lent_of(tc), Some((1, w.reply)));
    s.reply(root(REPLY), &[]).unwrap();
    s.check().unwrap();
    assert_eq!(has(&s), [false, false, true]);
    assert!(s.lent_of(tc).is_none());

    // The first caller's call ends while the second server has it:
    // it is the caller's again in that step, and both Reply objects
    // have forgotten it. The servers have no time; the inner answer,
    // when it comes, moves none.
    let mut s = w.s.clone();
    s.suspend(root(C)).unwrap();
    s.check().unwrap();
    assert_eq!(has(&s), [false, false, true]);
    assert!(s.lent_of(tc).is_none());
    assert!(s.lent_through(inner).is_none() && s.lent_through(w.reply).is_none());
    assert_eq!(s.held_by(inner), Some(b));
    s.reply(root(card), &[]).unwrap();
    s.check().unwrap();
    assert_eq!(has(&s), [false, false, true]);

    // The middle caller's call ends: the time is its own caller's
    // lending still, so the middle server has it back.
    let mut s = w.s.clone();
    s.suspend(root(B)).unwrap();
    s.check().unwrap();
    assert_eq!(has(&s), [false, true, false]);
    assert_eq!(s.lent_of(tc), Some((1, w.reply)));

    // Unbound while two deep: the first lender's call ends, and
    // nobody has it.
    let mut s = w.s.clone();
    s.unbind_sched(w.at(2)).unwrap();
    s.check().unwrap();
    assert_eq!(has(&s), [false, false, false]);
    assert_eq!(s.answer(c), Some(Err(Error::Cancelled)));
    assert!(s.held_by(w.reply).is_none() && s.held_by(inner) == Some(b));

    // The Reply object goes and another is made in its place: the
    // SchedContext does not take the new one for the old (review
    // finding C-L-2).
    let mut s = w.s.clone();
    s.delete(root(card), BIG).unwrap();
    s.check().unwrap();
    assert_eq!(has(&s), [false, true, false]);
    s.retype(root(MEMORY), Kind::Reply, 0, &[root(card)])
        .unwrap();
    s.check().unwrap();
    assert_eq!(s.lent_of(tc), Some((1, w.reply)));
}

/// A passive server with a reserve (kernel spec §6.2b): left with
/// work and no time, it goes on on its reserve; the reserve comes
/// off when it waits to receive or meets a caller with time; and it
/// is never lent.
#[test]
fn a_server_left_without_time_goes_on_on_its_reserve() {
    let (door, card) = (FREE[0], FREE[1]);
    let mut w = world();
    let (a, b, c) = (w.a, w.b, w.c);
    w.s.retype(U, Kind::SchedContext, 0, &[w.at(SPARE)])
        .unwrap();
    w.s.configure_sched(S::sched_control_slot(), w.at(SPARE), true)
        .unwrap();
    w.s.retype(root(MEMORY), Kind::Endpoint, 0, &[root(door)])
        .unwrap();
    w.s.retype(root(MEMORY), Kind::Reply, 0, &[root(card)])
        .unwrap();
    let obj = |s: &S, at: SlotRef| s.cap(at).unwrap().unwrap().obj;
    let (ta, tc, rs) = (
        obj(&w.s, w.at(0)),
        obj(&w.s, w.at(2)),
        obj(&w.s, w.at(SPARE)),
    );
    // It waits to receive and its own time is taken: the reserve,
    // set now, is not bound to a thread that waits.
    w.recv(b).unwrap();
    w.s.unbind_sched(w.at(1)).unwrap();
    w.s.set_reserve(root(B), Some(w.at(SPARE))).unwrap();
    w.s.check().unwrap();
    assert_eq!((w.s.reserve_of(b), w.s.sched_of(b)), (Some(rs), None));
    // What a reserve is refused.
    assert_eq!(
        w.s.set_reserve(root(B), Some(w.at(SPARE))),
        Err(Error::AlreadyMapped)
    );
    assert_eq!(
        w.s.set_reserve(root(A), Some(w.at(SPARE))),
        Err(Error::AlreadyMapped)
    );
    assert_eq!(
        w.s.bind_sched(root(B), w.at(SPARE)),
        Err(Error::AlreadyMapped)
    );
    // A call lends it the caller's time, as without a reserve.
    w.call(c, VIA_C, &[]).unwrap();
    assert_eq!(w.s.sched_of(b), Some(tc));
    // The caller's call ends in the middle of the request: the time
    // goes back, and the server goes on on its reserve.
    w.s.suspend(root(C)).unwrap();
    w.s.check().unwrap();
    assert_eq!((w.s.sched_of(c), w.s.sched_of(b)), (Some(tc), Some(rs)));
    assert!(w.s.can_run(b));
    let dead = w.s.clone();

    // Its answer finds nobody; it receives again and waits: the
    // reserve is off, and the next caller's time is lent.
    let mut s = dead.clone();
    assert_eq!(s.reply(root(REPLY), &[]), Err(Error::ReplyUsed));
    let out = OUT.map(|i| slot(w.bx, i));
    s.recv(b, root(EP), root(REPLY), &out, Accept::ANY, BIG)
        .unwrap();
    s.check().unwrap();
    assert_eq!(s.sched_of(b), None);
    assert!(matches!(s.wait_of(b), Some(Wait::Receiving { .. })));
    s.call(a, slot(w.bx, VIA_A), &[], &[], Accept::ANY, BIG)
        .unwrap();
    s.check().unwrap();
    assert_eq!((s.sched_of(b), s.sched_of(a)), (Some(ta), None));

    // The next caller waits already when it comes to receive: the
    // reserve comes off at the meeting and that caller's time is on.
    let mut s = dead.clone();
    s.call(a, slot(w.bx, VIA_A), &[], &[], Accept::ANY, BIG)
        .unwrap();
    assert_eq!(s.sched_of(b), Some(rs));
    s.recv(b, root(EP), root(REPLY), &out, Accept::ANY, BIG)
        .unwrap();
    s.check().unwrap();
    assert_eq!((s.sched_of(b), s.sched_of(a)), (Some(ta), None));
    assert_eq!(s.lent_of(ta), Some((1, w.reply)));

    // A reserve is not lent. A, passive and with no reserve, waits
    // at another endpoint: the server's call from its reserve is
    // refused and changes nothing.
    let mut s = dead.clone();
    s.recv(a, root(door), root(card), &[], Accept::ANY, BIG)
        .unwrap();
    s.unbind_sched(w.at(0)).unwrap();
    s.check().unwrap();
    let before = s.clone();
    assert_eq!(
        s.call(b, root(door), &[], &[], Accept::ANY, BIG),
        Err(Error::NotConfigured)
    );
    assert!(s == before);
    // The same when it waits in the queue and the receiver comes.
    let mut s = dead.clone();
    s.unbind_sched(w.at(0)).unwrap();
    s.call(b, root(door), &[], &[], Accept::ANY, BIG).unwrap();
    assert_eq!(s.sched_of(b), Some(rs));
    s.recv(a, root(door), root(card), &[], Accept::ANY, BIG)
        .unwrap();
    s.check().unwrap();
    assert_eq!(s.answer(b), Some(Err(Error::NotConfigured)));
    assert_eq!((s.sched_of(b), s.sched_of(a)), (Some(rs), None));
    assert!(matches!(s.wait_of(a), Some(Wait::Receiving { .. })));

    // Cleared while it runs on it: it has no time. And the reserve
    // deleted likewise.
    let mut s = dead.clone();
    s.set_reserve(root(B), None).unwrap();
    s.check().unwrap();
    assert_eq!((s.reserve_of(b), s.sched_of(b)), (None, None));
    assert_eq!(s.set_reserve(root(B), None), Err(Error::NotMapped));
    s.bind_sched(root(B), w.at(SPARE)).unwrap();
    let mut s = dead.clone();
    s.delete(w.at(SPARE), BIG).unwrap();
    s.check().unwrap();
    assert_eq!((s.reserve_of(b), s.sched_of(b)), (None, None));
    // `SchedContext.Unbind` on the reserve clears it too.
    let mut s = dead.clone();
    s.unbind_sched(w.at(SPARE)).unwrap();
    s.check().unwrap();
    assert_eq!((s.reserve_of(b), s.sched_of(b)), (None, None));
    assert_eq!(s.unbind_sched(w.at(SPARE)), Err(Error::NotMapped));

    // Its own time unbound while it runs: the reserve takes over.
    let mut s = dead;
    s.resume(root(C)).unwrap();
    s.set_reserve(root(C), None).unwrap_err();
    s.set_reserve(root(B), None).unwrap();
    s.set_reserve(root(C), Some(w.at(SPARE))).unwrap();
    assert_eq!(s.sched_of(c), Some(tc));
    s.unbind_sched(w.at(2)).unwrap();
    s.check().unwrap();
    assert_eq!(s.sched_of(c), Some(rs));
}
