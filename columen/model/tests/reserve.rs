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
