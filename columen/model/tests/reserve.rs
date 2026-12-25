//! A reserve under callers that cannot be served (kernel spec
//! §6.2b): a server that runs on its reserve sends them away a
//! bounded number an entry, stays able to run between the entries,
//! and reaches the caller behind them.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{Accept, Error, Give, Kind, ObjId, Progress, Rights, SlotRef, State, Wait};

type S = State<64, 64>;
const BIG: u32 = 1_000_000;
/// What one entry may send away in this test, and how many callers
/// that cannot be served stand before the one that can: ten times
/// that.
const EACH: u32 = 2;
const BAD: u16 = 20;

fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
// Thread `i` (the server is 0, the good caller the last) and its
// SchedContext.
const fn thread(i: u16) -> u16 {
    2 + i
}
const fn time(i: u16) -> u16 {
    26 + i
}
const SPACE: u16 = 50;
const DOOR: u16 = 51;
const CARD: u16 = 52;
const SPARE: u16 = 53;
const GIFT: u16 = 54;

/// Twenty callers that cannot be served any more wait before one
/// that can. The server, passive and on its reserve, receives with
/// two steps an entry: nine entries are `Preempted`, each has sent
/// two away for good and leaves the server on its reserve and able
/// to run, and the tenth sends the last two away and meets the good
/// caller, whose time takes over from the reserve. An entry with
/// more steps that comes in the middle does the rest in one.
#[test]
fn a_server_on_its_reserve_gets_through_callers_it_cannot_serve() {
    let mut s = S::boot_with_sched(24).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    let obj = |s: &S, at: u16| -> ObjId { s.cap(root(at)).unwrap().unwrap().obj };
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    let good = BAD + 1;
    for i in 0..=good {
        s.retype(u, Kind::Thread, 0, &[root(thread(i))]).unwrap();
        s.set_space(root(thread(i)), root(SPACE)).unwrap();
        if i != 0 {
            s.retype(u, Kind::SchedContext, 0, &[root(time(i))])
                .unwrap();
            s.bind_sched(root(thread(i)), root(time(i))).unwrap();
            s.configure_sched(S::sched_control_slot(), root(time(i)), true)
                .unwrap();
        }
        s.resume(root(thread(i))).unwrap();
    }
    s.retype(u, Kind::Endpoint, 0, &[root(DOOR)]).unwrap();
    s.retype(u, Kind::Reply, 0, &[root(CARD)]).unwrap();
    s.retype(u, Kind::SchedContext, 0, &[root(SPARE)]).unwrap();
    s.configure_sched(S::sched_control_slot(), root(SPARE), true)
        .unwrap();
    s.copy(root(SPACE), root(GIFT), Rights::READ).unwrap();
    let (server, reserve) = (obj(&s, thread(0)), obj(&s, SPARE));
    // A thread with no time and no wait is on its reserve at once.
    assert!(!s.can_run(server));
    s.set_reserve(root(thread(0)), Some(root(SPARE))).unwrap();
    s.check().unwrap();
    assert_eq!(s.sched_of(server), Some(reserve));
    assert!(s.can_run(server));
    // The callers queue; what the first twenty offer is then gone.
    for i in 1..=good {
        let gift = [(root(GIFT), Give::Copy(Rights::READ))];
        let items: &[(SlotRef, Give)] = if i == good { &[] } else { &gift };
        let called = s.call(obj(&s, thread(i)), root(DOOR), items, &[], Accept::ANY, BIG);
        assert_eq!(called, Ok(Progress::Done), "caller {i}");
    }
    s.delete(root(GIFT), BIG).unwrap();
    s.check().unwrap();
    let door = obj(&s, DOOR);
    assert_eq!(s.waiters(door), usize::from(good));
    let recv =
        |s: &mut S, budget: u32| s.recv(server, root(DOOR), root(CARD), &[], Accept::ANY, budget);
    let gone = |s: &S, i: u16| s.answer(obj(s, thread(i)));

    let mut entries = 0;
    let mut midway = None;
    while s.waiters(door) > 3 {
        if s.waiters(door) == 5 {
            midway = Some(s.clone());
        }
        let before = s.waiters(door);
        assert_eq!(recv(&mut s, EACH), Ok(Progress::Preempted));
        s.check().unwrap();
        entries += 1;
        // Two are away for good, in the order they came.
        assert_eq!(s.waiters(door), before - 2);
        for i in 1..=2 * entries {
            assert_eq!(gone(&s, i), Some(Err(Error::EmptySlot)), "caller {i}");
        }
        assert!(gone(&s, 2 * entries + 1).is_none());
        // The server is where it was: on its reserve, able to run,
        // waiting for nothing.
        assert_eq!(s.sched_of(server), Some(reserve));
        assert!(s.can_run(server) && s.wait_of(server).is_none());
    }
    assert_eq!(entries, BAD / 2 - 1);
    // The next entry sends the last two away and, in the middle of
    // that work, meets the caller that can be served: its time is
    // lent, and the reserve rests.
    let lent = obj(&s, time(good));
    assert_eq!(recv(&mut s, EACH), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.sched_of(server), Some(lent));
    assert!(matches!(
        s.wait_of(obj(&s, thread(good))),
        Some(Wait::Answering { .. })
    ));
    assert!(s.wait_of(server).is_none());
    for i in 1..=BAD {
        assert_eq!(gone(&s, i), Some(Err(Error::EmptySlot)), "caller {i}");
    }
    let end = s;

    // One entry with steps for the last four: what the entries
    // before it sent away stays sent away, and the end is the same.
    let mut s = midway.unwrap();
    assert_eq!(recv(&mut s, 2 * EACH), Ok(Progress::Done));
    s.check().unwrap();
    assert!(s == end, "one entry and two ended differently");
}

/// What a reserve is never: lent, and made of lent time. A caller
/// on its reserve meets a receiver on its own, and each goes on on
/// its own; time that is lent and that nobody holds is refused as a
/// reserve.
#[test]
fn a_reserve_is_not_lent_and_lent_time_is_no_reserve() {
    let mut s = S::boot_with_sched(24).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    let obj = |s: &S, at: u16| -> ObjId { s.cap(root(at)).unwrap().unwrap().obj };
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    // Threads 0 to 3 with time of their own; 10 and 11 are spare
    // SchedContexts.
    for i in [0, 1, 2, 3, 10, 11] {
        s.retype(u, Kind::SchedContext, 0, &[root(time(i))])
            .unwrap();
        s.configure_sched(S::sched_control_slot(), root(time(i)), true)
            .unwrap();
        if i < 10 {
            s.retype(u, Kind::Thread, 0, &[root(thread(i))]).unwrap();
            s.set_space(root(thread(i)), root(SPACE)).unwrap();
            s.bind_sched(root(thread(i)), root(time(i))).unwrap();
            s.resume(root(thread(i))).unwrap();
        }
    }
    s.retype(u, Kind::Endpoint, 0, &[root(DOOR)]).unwrap();
    s.retype(u, Kind::Reply, 0, &[root(CARD)]).unwrap();
    let recv = |s: &mut S, i: u16| {
        s.recv(
            obj(s, thread(i)),
            root(DOOR),
            root(CARD),
            &[],
            Accept::ANY,
            BIG,
        )
    };
    let call =
        |s: &mut S, i: u16| s.call(obj(s, thread(i)), root(DOOR), &[], &[], Accept::ANY, BIG);
    let (server, caller) = (obj(&s, thread(0)), obj(&s, thread(1)));
    let start = s.clone();

    // Both lose their own time and go on on their reserves.
    for (i, spare) in [(0, 10), (1, 11)] {
        s.set_reserve(root(thread(i)), Some(root(time(spare))))
            .unwrap();
        s.unbind_sched(root(time(i))).unwrap();
    }
    s.check().unwrap();
    let (rs, rc) = (obj(&s, time(10)), obj(&s, time(11)));
    assert_eq!(
        (s.sched_of(server), s.sched_of(caller)),
        (Some(rs), Some(rc))
    );
    assert_eq!(call(&mut s, 1), Ok(Progress::Done));
    assert_eq!(recv(&mut s, 0), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(
        (s.sched_of(server), s.sched_of(caller)),
        (Some(rs), Some(rc))
    );
    assert_eq!((s.lent_of(rs), s.lent_of(rc)), (None, None));
    assert!(matches!(s.wait_of(caller), Some(Wait::Answering { .. })));
    s.reply(root(CARD), &[]).unwrap();
    s.check().unwrap();
    assert_eq!(
        (s.sched_of(server), s.sched_of(caller)),
        (Some(rs), Some(rc))
    );

    // A passive server is deleted while it holds its caller's time:
    // the time is lent still and nobody's, and no thread's reserve.
    let mut s = start;
    assert_eq!(recv(&mut s, 0), Ok(Progress::Done));
    s.unbind_sched(root(time(0))).unwrap();
    assert_eq!(call(&mut s, 1), Ok(Progress::Done));
    let lent = obj(&s, time(1));
    assert_eq!(s.sched_of(server), Some(lent));
    s.delete(root(thread(0)), BIG).unwrap();
    s.check().unwrap();
    assert!(s.lent_of(lent).is_some());
    assert!((1..4).all(|i| s.sched_of(obj(&s, thread(i))) != Some(lent)));
    let before = s.clone();
    assert_eq!(
        s.set_reserve(root(thread(2)), Some(root(time(1)))),
        Err(Error::AlreadyMapped)
    );
    assert!(s == before, "a refused call changed something");
}

/// The reserve's budget ends in the middle of that work: the server
/// is out of time until the period ends, what it sent away stays
/// sent away, and in the next period it goes on from the head of
/// the queue and reaches the caller that can be served.
#[test]
fn a_reserve_out_of_budget_goes_on_next_period_from_the_head_of_the_queue() {
    const FEW: u16 = 6;
    let mut s = S::boot_with_sched(24).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    let obj = |s: &S, at: u16| -> ObjId { s.cap(root(at)).unwrap().unwrap().obj };
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    let good = FEW + 1;
    for i in 0..=good {
        s.retype(u, Kind::Thread, 0, &[root(thread(i))]).unwrap();
        s.set_space(root(thread(i)), root(SPACE)).unwrap();
        if i != 0 {
            s.retype(u, Kind::SchedContext, 0, &[root(time(i))])
                .unwrap();
            s.bind_sched(root(thread(i)), root(time(i))).unwrap();
            s.configure_sched(S::sched_control_slot(), root(time(i)), true)
                .unwrap();
        }
        s.resume(root(thread(i))).unwrap();
    }
    s.retype(u, Kind::Endpoint, 0, &[root(DOOR)]).unwrap();
    s.retype(u, Kind::Reply, 0, &[root(CARD)]).unwrap();
    s.retype(u, Kind::SchedContext, 0, &[root(SPARE)]).unwrap();
    // The reserve: 10 counts in every 100.
    s.configure_budget(S::sched_control_slot(), root(SPARE), 10, 100, 0)
        .unwrap();
    s.copy(root(SPACE), root(GIFT), Rights::READ).unwrap();
    let (server, reserve) = (obj(&s, thread(0)), obj(&s, SPARE));
    s.set_reserve(root(thread(0)), Some(root(SPARE))).unwrap();
    for i in 1..=good {
        let gift = [(root(GIFT), Give::Copy(Rights::READ))];
        let items: &[(SlotRef, Give)] = if i == good { &[] } else { &gift };
        let called = s.call(obj(&s, thread(i)), root(DOOR), items, &[], Accept::ANY, BIG);
        assert_eq!(called, Ok(Progress::Done), "caller {i}");
    }
    s.delete(root(GIFT), BIG).unwrap();
    let door = obj(&s, DOOR);
    let recv = |s: &mut S| s.recv(server, root(DOOR), root(CARD), &[], Accept::ANY, EACH);
    let gone = |s: &S, i: u16| s.answer(obj(s, thread(i)));

    // It runs, sends two away, and has used its budget up.
    s.begins(server).unwrap();
    assert!(s.can_run(server));
    assert_eq!(recv(&mut s), Ok(Progress::Preempted));
    assert_eq!(s.charge(server, 10), Ok(true));
    s.check().unwrap();
    assert!(!s.can_run(server), "out of budget, it does not run");
    assert_eq!(s.sched_of(server), Some(reserve));
    assert_eq!(s.left_of(reserve), Some(0));
    assert_eq!(s.waiters(door), usize::from(good) - 2);
    // Before the period ends nothing brings it back.
    s.advance(99).unwrap();
    s.expire(0).unwrap();
    assert!(!s.can_run(server));
    // The period ends: it has its budget again, and what it sent
    // away is away still.
    s.advance(100).unwrap();
    s.expire(0).unwrap();
    s.check().unwrap();
    assert!(s.can_run(server));
    s.begins(server).unwrap();
    assert_eq!(s.left_of(reserve), Some(10));
    assert_eq!(s.waiters(door), usize::from(good) - 2);
    for i in 1..=2 {
        assert_eq!(gone(&s, i), Some(Err(Error::EmptySlot)), "caller {i}");
    }
    assert!(gone(&s, 3).is_none());
    assert_eq!(recv(&mut s), Ok(Progress::Preempted));
    assert_eq!(recv(&mut s), Ok(Progress::Done));
    s.check().unwrap();
    for i in 1..=FEW {
        assert_eq!(gone(&s, i), Some(Err(Error::EmptySlot)), "caller {i}");
    }
    assert_eq!(s.sched_of(server), Some(obj(&s, time(good))));
    assert!(matches!(
        s.wait_of(obj(&s, thread(good))),
        Some(Wait::Answering { .. })
    ));
}

/// What a Reply object says of its caller (kernel spec §6.2c): the
/// number of the meeting while it holds one, nought when it holds
/// none (also while a receiver waits with it), another number for
/// the next caller; and how many it let go without an answer, by a
/// cancellation or the caller's deletion. Both need the read right.
#[test]
fn a_reply_object_says_whether_its_caller_is_there() {
    let mut s = S::boot_with_sched(24).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    let obj = |s: &S, at: u16| -> ObjId { s.cap(root(at)).unwrap().unwrap().obj };
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    for i in 0..4 {
        s.retype(u, Kind::Thread, 0, &[root(thread(i))]).unwrap();
        s.retype(u, Kind::SchedContext, 0, &[root(time(i))])
            .unwrap();
        s.set_space(root(thread(i)), root(SPACE)).unwrap();
        s.bind_sched(root(thread(i)), root(time(i))).unwrap();
        s.configure_sched(S::sched_control_slot(), root(time(i)), true)
            .unwrap();
        s.resume(root(thread(i))).unwrap();
    }
    s.retype(u, Kind::Endpoint, 0, &[root(DOOR)]).unwrap();
    s.retype(u, Kind::Reply, 0, &[root(CARD)]).unwrap();
    let recv = |s: &mut S| {
        s.recv(
            obj(s, thread(0)),
            root(DOOR),
            root(CARD),
            &[],
            Accept::ANY,
            BIG,
        )
    };
    let call =
        |s: &mut S, i: u16| s.call(obj(s, thread(i)), root(DOOR), &[], &[], Accept::ANY, BIG);
    let says = |s: &S| (s.reply_meeting(root(CARD)), s.reply_lost(root(CARD)));

    // New, and while a receiver waits with it: nobody.
    assert_eq!(says(&s), (Ok(0), Ok(0)));
    recv(&mut s).unwrap();
    assert_eq!(says(&s), (Ok(0), Ok(0)));
    // A caller met by a waiting receiver; answered.
    call(&mut s, 1).unwrap();
    assert_eq!(says(&s), (Ok(1), Ok(0)));
    s.reply(root(CARD), &[]).unwrap();
    assert_eq!(says(&s), (Ok(0), Ok(0)));
    // A caller that waited first; its call is cancelled.
    call(&mut s, 2).unwrap();
    assert_eq!(says(&s), (Ok(0), Ok(0)));
    recv(&mut s).unwrap();
    assert_eq!(says(&s), (Ok(2), Ok(0)));
    s.suspend(root(thread(2))).unwrap();
    assert_eq!(says(&s), (Ok(0), Ok(1)));
    assert_eq!(s.reply(root(CARD), &[]), Err(Error::ReplyUsed));
    assert_eq!(says(&s), (Ok(0), Ok(1)));
    // The next caller comes by another number; it is deleted.
    recv(&mut s).unwrap();
    call(&mut s, 3).unwrap();
    assert_eq!(says(&s), (Ok(3), Ok(1)));
    s.delete(root(thread(3)), BIG).unwrap();
    s.check().unwrap();
    assert_eq!(says(&s), (Ok(0), Ok(2)));
    // The questions change nothing, and need the read right.
    let before = s.clone();
    let _ = says(&s);
    assert!(s == before);
    s.copy(root(CARD), root(GIFT), Rights::WRITE).unwrap();
    assert_eq!(s.reply_meeting(root(GIFT)), Err(Error::NoRights));
    assert_eq!(s.reply_lost(root(GIFT)), Err(Error::NoRights));
    assert_eq!(s.reply_meeting(root(DOOR)), Err(Error::WrongKind));
    assert_eq!(s.reply_lost(root(SPARE)), Err(Error::EmptySlot));
    // A Reply object made anew counts from the start.
    s.delete(root(GIFT), BIG).unwrap();
    s.delete(root(CARD), BIG).unwrap();
    s.retype(u, Kind::Reply, 0, &[root(CARD)]).unwrap();
    assert_eq!(says(&s), (Ok(0), Ok(0)));
}
