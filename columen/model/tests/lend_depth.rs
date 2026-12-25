//! How deep a SchedContext is lent (kernel spec §6.2): a chain of
//! passive servers ends at `MAX_LEND_DEPTH`.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{Accept, Error, Kind, ObjId, Progress, SlotRef, State, Wait, MAX_LEND_DEPTH};

type S = State<64, 64>;
const BIG: u32 = 1_000_000;
const DEEP: u16 = 8;

fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
// Thread `i` of ten, its SchedContext, and for each but the first
// the endpoint it serves and its Reply object.
const fn thread(i: u16) -> u16 {
    2 + i
}
const fn time(i: u16) -> u16 {
    14 + i
}
const fn door(i: u16) -> u16 {
    26 + i
}
const fn card(i: u16) -> u16 {
    38 + i
}
const SPACE: u16 = 50;

/// The ninth server in a row is not lent the time: the call that
/// would lend it is refused with `TooDeep`, the caller keeps what it
/// was lent, and the server waits on. With the chain one shorter the
/// same call goes through.
#[test]
fn a_chain_of_passive_servers_ends_at_the_depth_limit() {
    assert_eq!(DEEP, u16::from(MAX_LEND_DEPTH));
    let mut s = S::boot_with_sched(24).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    let obj = |s: &S, at: u16| -> ObjId { s.cap(root(at)).unwrap().unwrap().obj };
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    for i in 0..=DEEP + 1 {
        s.retype(u, Kind::Thread, 0, &[root(thread(i))]).unwrap();
        s.retype(u, Kind::SchedContext, 0, &[root(time(i))])
            .unwrap();
        s.set_space(root(thread(i)), root(SPACE)).unwrap();
        s.bind_sched(root(thread(i)), root(time(i))).unwrap();
        s.configure_sched(S::sched_control_slot(), root(time(i)), true)
            .unwrap();
        s.resume(root(thread(i))).unwrap();
    }
    // Every server receives and is then passive.
    for i in 1..=DEEP + 1 {
        s.retype(u, Kind::Endpoint, 0, &[root(door(i))]).unwrap();
        s.retype(u, Kind::Reply, 0, &[root(card(i))]).unwrap();
        let done = s.recv(
            obj(&s, thread(i)),
            root(door(i)),
            root(card(i)),
            &[],
            Accept::ANY,
            BIG,
        );
        assert_eq!(done, Ok(Progress::Done));
        s.unbind_sched(root(time(i))).unwrap();
    }
    s.check().unwrap();
    let lent = obj(&s, time(0));
    let call = |s: &mut S, i: u16| {
        s.call(
            obj(s, thread(i)),
            root(door(i + 1)),
            &[],
            &[],
            Accept::ANY,
            BIG,
        )
    };
    for i in 0..DEEP {
        assert_eq!(call(&mut s, i), Ok(Progress::Done), "server {i}");
        s.check().unwrap();
        assert_eq!(s.sched_of(obj(&s, thread(i + 1))), Some(lent));
        assert_eq!(
            s.lent_of(lent),
            Some((u8::try_from(i + 1).unwrap(), obj(&s, card(i + 1))))
        );
    }
    // The last of them holds it, and can lend it no further.
    let before = s.clone();
    assert_eq!(call(&mut s, DEEP), Err(Error::TooDeep));
    assert!(s == before, "a refused call changed something");
    // One step back, the same call is within the limit.
    s.reply(root(card(DEEP)), &[]).unwrap();
    s.check().unwrap();
    assert_eq!(s.lent_of(lent).map(|l| l.0), Some(MAX_LEND_DEPTH - 1));
    s.recv(
        obj(&s, thread(DEEP)),
        root(door(DEEP)),
        root(card(DEEP)),
        &[],
        Accept::ANY,
        BIG,
    )
    .unwrap();
    // Thread `DEEP - 1` has the time again and calls the last server
    // directly: depth eight once more, and allowed.
    let direct = s.call(
        obj(&s, thread(DEEP - 1)),
        root(door(DEEP + 1)),
        &[],
        &[],
        Accept::ANY,
        BIG,
    );
    assert_eq!(direct, Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.lent_of(lent).map(|l| l.0), Some(MAX_LEND_DEPTH));
    assert_eq!(s.sched_of(obj(&s, thread(DEEP + 1))), Some(lent));

    // The same limit when the caller waits first and the server
    // comes to it: the caller is sent away with `TooDeep`, keeping
    // the time, and the server waits.
    let mut s = before.clone();
    let last = obj(&s, thread(DEEP + 1));
    s.suspend(root(thread(DEEP + 1))).unwrap();
    s.resume(root(thread(DEEP + 1))).unwrap();
    assert_eq!(call(&mut s, DEEP), Ok(Progress::Done));
    assert!(s.answer(obj(&s, thread(DEEP))).is_none());
    let came = s.recv(
        last,
        root(door(DEEP + 1)),
        root(card(DEEP + 1)),
        &[],
        Accept::ANY,
        BIG,
    );
    assert_eq!(came, Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.answer(obj(&s, thread(DEEP))), Some(Err(Error::TooDeep)));
    assert_eq!(s.sched_of(obj(&s, thread(DEEP))), Some(lent));
    assert_eq!(s.sched_of(last), None);
    assert!(matches!(s.wait_of(last), Some(Wait::Receiving { .. })));

    // And the same when the server that comes runs on its reserve:
    // a reserve is time to work on, not a way round the limit.
    let mut s = before;
    s.set_reserve(root(thread(DEEP + 1)), Some(root(time(DEEP + 1))))
        .unwrap();
    s.suspend(root(thread(DEEP + 1))).unwrap();
    s.resume(root(thread(DEEP + 1))).unwrap();
    let reserve = obj(&s, time(DEEP + 1));
    assert_eq!(s.sched_of(last), Some(reserve));
    assert_eq!(call(&mut s, DEEP), Ok(Progress::Done));
    let came = s.recv(
        last,
        root(door(DEEP + 1)),
        root(card(DEEP + 1)),
        &[],
        Accept::ANY,
        BIG,
    );
    assert_eq!(came, Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.answer(obj(&s, thread(DEEP))), Some(Err(Error::TooDeep)));
    assert_eq!(s.sched_of(obj(&s, thread(DEEP))), Some(lent));
    assert_eq!(s.sched_of(last), None);
    assert!(matches!(s.wait_of(last), Some(Wait::Receiving { .. })));
}
