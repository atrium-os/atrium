//! Time: a wait with a deadline, and the timer of each core (kernel
//! spec §8.1).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{
    Error, Kind, ObjId, Rights, Signalled, SlotAddr, SlotRef, State, Wait, Waited, FOREVER,
    MOST_EXPIRED,
};

const CN: usize = 16;
type S = State<32, CN>;

fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
const U: SlotRef = S::BOOT_UNTYPED_SLOT;
// Three threads, their address space, a CNode that is their root, and
// in it: three SchedContexts, three notifications, and a capability
// to signal each.
const THREADS: [u16; 3] = [2, 3, 4];
const SPACE: u16 = 5;
const BOX: u16 = 6;
const TIMES: [u16; 3] = [1, 2, 3];
const BELLS: [u16; 3] = [4, 5, 6];
const RINGS: [u16; 3] = [7, 8, 9];

struct W {
    s: S,
    bx: ObjId,
    t: [ObjId; 3],
    n: [ObjId; 3],
}

impl W {
    fn at(&self, index: u16) -> SlotRef {
        SlotRef {
            cnode: self.bx,
            index,
        }
    }
    /// Thread `who` waits on its own notification until `deadline`.
    fn waits(&mut self, who: usize, deadline: u64) -> Result<Waited, Error> {
        let named = SlotAddr {
            via: None,
            index: BELLS[who],
        };
        self.s.wait_until(self.t[who], named, deadline)
    }
    fn waiting(&self, who: usize) -> bool {
        matches!(self.s.wait_of(self.t[who]), Some(Wait::Notified { .. }))
    }
}

fn world() -> W {
    let mut s = S::boot_with_sched(24).unwrap();
    let obj = |s: &S, r: SlotRef| s.cap(r).unwrap().unwrap().obj;
    s.retype(U, Kind::Thread, 0, &THREADS.map(root)).unwrap();
    s.retype(U, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    s.retype(U, Kind::CNode, 0, &[root(BOX)]).unwrap();
    let bx = obj(&s, root(BOX));
    let at = |index: u16| SlotRef { cnode: bx, index };
    s.retype(U, Kind::SchedContext, 0, &TIMES.map(at)).unwrap();
    s.retype(U, Kind::Notification, 0, &BELLS.map(at)).unwrap();
    for i in 0..3 {
        s.set_space(root(THREADS[i]), root(SPACE)).unwrap();
        s.set_root(root(THREADS[i]), root(BOX), 64).unwrap();
        s.bind_sched(root(THREADS[i]), at(TIMES[i])).unwrap();
        s.configure_sched(S::sched_control_slot(), at(TIMES[i]), true)
            .unwrap();
        s.resume(root(THREADS[i])).unwrap();
        s.copy(at(BELLS[i]), at(RINGS[i]), Rights::WRITE).unwrap();
    }
    s.check().unwrap();
    W {
        t: THREADS.map(|i| obj(&s, root(i))),
        n: BELLS.map(|i| obj(&s, at(i))),
        bx,
        s,
    }
}

/// The counter only goes up.
#[test]
fn time_never_goes_back() {
    let mut w = world();
    assert_eq!(w.s.now(), 0);
    w.s.advance(40).unwrap();
    w.s.advance(40).unwrap();
    assert_eq!(w.s.advance(39), Err(Error::Internal));
    assert_eq!(w.s.now(), 40);
}

/// Nought polls, a count that has passed is refused with `TimedOut`
/// and nothing waits, and bits that are there are taken whatever the
/// deadline says.
#[test]
fn a_deadline_that_has_passed_waits_for_nothing_and_bits_win() {
    let mut w = world();
    w.s.advance(100).unwrap();
    let before = w.s.clone();
    assert_eq!(w.waits(0, 0), Err(Error::NotReady));
    assert_eq!(w.waits(0, 100), Err(Error::TimedOut));
    assert_eq!(w.waits(0, 7), Err(Error::TimedOut));
    assert!(w.s == before);
    assert_eq!(w.s.signal(w.at(RINGS[0])), Ok(Signalled::Kept));
    for deadline in [0, 7, 100, 101, FOREVER] {
        assert_eq!(w.s.signal(w.at(RINGS[0])), Ok(Signalled::Kept));
        assert_eq!(w.waits(0, deadline), Ok(Waited::Had(1)), "{deadline}");
        assert_eq!(w.s.deadline_of(w.t[0]), None);
    }
    w.s.check().unwrap();
}

/// A wait with a deadline lasts until the time has reached it and
/// the timer is looked at: time passing alone ends nothing, and a
/// look before the time ends nothing. It ends as a cancellation
/// does, with `TimedOut`.
#[test]
fn a_wait_ends_with_timed_out_when_its_timer_is_looked_at() {
    let mut w = world();
    assert_eq!(w.waits(0, 100), Ok(Waited::Waits));
    assert_eq!(w.s.deadline_of(w.t[0]), Some(100));
    assert_eq!(w.s.timer_of(0), Some(100));
    assert_eq!(w.s.timer_of(1), None);
    w.s.check().unwrap();
    w.s.advance(99).unwrap();
    assert_eq!(w.s.expire(0), Ok(0));
    assert!(w.waiting(0));
    w.s.advance(100).unwrap();
    assert!(w.waiting(0));
    assert_eq!(w.s.expire(1), Ok(0));
    assert!(w.waiting(0));
    assert_eq!(w.s.expire(0), Ok(1));
    assert!(!w.waiting(0));
    assert_eq!(w.s.answer(w.t[0]), Some(Err(Error::TimedOut)));
    assert_eq!(w.s.waiter_of(w.n[0]), None);
    assert_eq!((w.s.deadline_of(w.t[0]), w.s.timer_of(0)), (None, None));
    assert_eq!(w.s.expire(0), Ok(0));
    w.s.check().unwrap();
    // A wait for good has no deadline and is on no timer.
    assert_eq!(w.waits(0, FOREVER), Ok(Waited::Waits));
    assert_eq!((w.s.deadline_of(w.t[0]), w.s.timer_of(0)), (None, None));
    w.s.advance(u64::MAX).unwrap();
    assert_eq!(w.s.expire(0), Ok(0));
    assert!(w.waiting(0));
    w.s.check().unwrap();
}

/// A signal that comes before the look ends the wait with the bits,
/// and the deadline with it: the look finds nothing.
#[test]
fn a_signal_before_the_look_ends_the_wait_with_the_bits() {
    let mut w = world();
    assert_eq!(w.waits(0, 100), Ok(Waited::Waits));
    w.s.advance(500).unwrap();
    assert_eq!(w.s.signal(w.at(RINGS[0])), Ok(Signalled::Woke(w.t[0])));
    assert_eq!(w.s.answer(w.t[0]), Some(Ok(1)));
    assert_eq!((w.s.deadline_of(w.t[0]), w.s.timer_of(0)), (None, None));
    assert_eq!(w.s.expire(0), Ok(0));
    assert_eq!(w.s.answer(w.t[0]), Some(Ok(1)));
    w.s.check().unwrap();
}

/// One look ends at most `MOST_EXPIRED` waits, the earliest first and
/// of two alike the one that began first; the timer then still
/// stands at a count that has passed.
#[test]
fn a_look_ends_a_bounded_number_of_waits_earliest_first() {
    assert_eq!(MOST_EXPIRED, 2);
    let mut w = world();
    assert_eq!(w.waits(2, 30), Ok(Waited::Waits));
    assert_eq!(w.waits(0, 30), Ok(Waited::Waits));
    assert_eq!(w.waits(1, 20), Ok(Waited::Waits));
    assert_eq!(w.s.timer_of(0), Some(20));
    w.s.advance(25).unwrap();
    assert_eq!(w.s.expire(0), Ok(1));
    assert_eq!(
        [w.waiting(0), w.waiting(1), w.waiting(2)],
        [true, false, true]
    );
    assert_eq!(w.s.timer_of(0), Some(30));
    // Again with all three passed.
    assert_eq!(w.waits(1, 26), Ok(Waited::Waits));
    w.s.advance(1000).unwrap();
    assert_eq!(w.s.expire(0), Ok(2));
    // The one at 26, and of the two at 30 the one that began first.
    assert_eq!(
        [w.waiting(0), w.waiting(1), w.waiting(2)],
        [true, false, false]
    );
    assert_eq!(w.s.timer_of(0), Some(30));
    assert_eq!(w.s.expire(0), Ok(1));
    assert_eq!(w.s.timer_of(0), None);
    for t in w.t {
        assert_eq!(w.s.answer(t), Some(Err(Error::TimedOut)));
    }
    w.s.check().unwrap();
}

/// A deadline is on the timer of the core its thread's time is on,
/// goes with the time to another core, and stays on the core of the
/// last time the thread had when it has none any more.
#[test]
fn a_deadline_is_on_the_timer_of_the_core_the_threads_time_is_on() {
    let mut w = world();
    let control = S::sched_control_slot();
    w.s.configure_sched_on(control, w.at(TIMES[1]), true, 1)
        .unwrap();
    assert_eq!(w.waits(0, 50), Ok(Waited::Waits));
    assert_eq!(w.waits(1, 40), Ok(Waited::Waits));
    assert_eq!((w.s.timer_of(0), w.s.timer_of(1)), (Some(50), Some(40)));
    assert_eq!(
        (w.s.timer_core(w.t[0]), w.s.timer_core(w.t[1])),
        (Some(0), Some(1))
    );
    w.s.advance(60).unwrap();
    // The time of the first moves to core 2 while it waits.
    w.s.configure_sched_on(control, w.at(TIMES[0]), true, 2)
        .unwrap();
    assert_eq!((w.s.timer_of(0), w.s.timer_of(2)), (None, Some(50)));
    assert_eq!(w.s.expire(0), Ok(0));
    assert!(w.waiting(0));
    // The second loses its time altogether: its deadline stays where
    // it was.
    w.s.delete(w.at(TIMES[1]), 64).unwrap();
    assert_eq!(w.s.home_of(w.t[1]), None);
    assert_eq!(
        (w.s.timer_core(w.t[1]), w.s.timer_of(1)),
        (Some(1), Some(40))
    );
    w.s.check().unwrap();
    assert_eq!(w.s.expire(1), Ok(1));
    assert_eq!(w.s.expire(2), Ok(1));
    assert!(!w.waiting(0) && !w.waiting(1));
    w.s.check().unwrap();
}

/// Whatever ends a wait ends its deadline: suspending the thread, the
/// notification going, the thread going.
#[test]
fn whatever_ends_a_wait_ends_its_deadline() {
    let mut w = world();
    for who in 0..3 {
        assert_eq!(
            w.waits(who, 10 + u64::try_from(who).unwrap()),
            Ok(Waited::Waits)
        );
    }
    assert_eq!(w.s.timer_of(0), Some(10));
    w.s.suspend(root(THREADS[0])).unwrap();
    assert_eq!((w.s.deadline_of(w.t[0]), w.s.timer_of(0)), (None, Some(11)));
    assert_eq!(w.s.answer(w.t[0]), Some(Err(Error::Cancelled)));
    w.s.delete(w.at(RINGS[1]), 64).unwrap();
    w.s.delete(w.at(BELLS[1]), 64).unwrap();
    assert_eq!((w.s.deadline_of(w.t[1]), w.s.timer_of(0)), (None, Some(12)));
    assert_eq!(w.s.answer(w.t[1]), Some(Err(Error::PeerGone)));
    w.s.delete(root(THREADS[2]), 64).unwrap();
    assert_eq!(w.s.timer_of(0), None);
    w.s.advance(1000).unwrap();
    assert_eq!(w.s.expire(0), Ok(0));
    w.s.check().unwrap();
}
