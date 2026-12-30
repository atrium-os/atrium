//! A second SchedContext (kernel spec §8.4): whoever has the first
//! goes on on the second when the first is used up, and is back on
//! the first after its next wait.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::large_unopt_stack_frames,
    clippy::panic
)]

use columen_model::{
    Accept, Error, Kind, ObjId, Progress, Rights, SlotAddr, SlotRef, State, Wait, FOREVER,
};

type S = State<40, 40>;
const U: SlotRef = S::BOOT_UNTYPED_SLOT;
const BIG: u32 = 1_000_000;

const fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
// Three threads: a client, a server it calls and a server that one
// calls. Four SchedContexts. A notification for each thread, and an
// endpoint and a Reply object for each server.
const THREADS: [u16; 3] = [2, 3, 4];
const SPACE: u16 = 5;
const TIMES: [u16; 4] = [6, 7, 8, 9];
const BELLS: [u16; 3] = [10, 11, 12];
const DOORS: [u16; 3] = [0, 13, 14];
const CARDS: [u16; 3] = [0, 15, 16];

struct W {
    s: S,
    t: [ObjId; 3],
}

impl W {
    fn new() -> W {
        let mut s = S::boot_with_sched(24).unwrap();
        s.retype(U, Kind::Thread, 0, &THREADS.map(root)).unwrap();
        s.retype(U, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
        s.retype(U, Kind::SchedContext, 0, &TIMES.map(root))
            .unwrap();
        s.retype(U, Kind::Notification, 0, &BELLS.map(root))
            .unwrap();
        for i in 1..3 {
            s.retype(U, Kind::Endpoint, 0, &[root(DOORS[i])]).unwrap();
            s.retype(U, Kind::Reply, 0, &[root(CARDS[i])]).unwrap();
        }
        let own = S::ROOT_CNODE_SLOT;
        for t in THREADS {
            s.set_space(root(t), root(SPACE)).unwrap();
            s.set_root(root(t), own, 64).unwrap();
            s.resume(root(t)).unwrap();
        }
        let t = THREADS.map(|i| s.cap(root(i)).unwrap().unwrap().obj);
        W { s, t }
    }
    /// Another thread in the place of one that is gone.
    fn begins(&mut self, who: usize) {
        let at = root(THREADS[who]);
        self.s.retype(U, Kind::Thread, 0, &[at]).unwrap();
        self.s.set_space(at, root(SPACE)).unwrap();
        self.s.set_root(at, S::ROOT_CNODE_SLOT, 64).unwrap();
        self.s.resume(at).unwrap();
        self.t[who] = self.s.cap(at).unwrap().unwrap().obj;
    }
    fn time(&self, i: usize) -> ObjId {
        self.s.cap(root(TIMES[i])).unwrap().unwrap().obj
    }
    fn give(&mut self, i: usize, budget: u64, period: u64) -> Result<(), Error> {
        self.s
            .configure_budget(S::sched_control_slot(), root(TIMES[i]), budget, period, 0)
    }
    fn link(&mut self, first: usize, second: Option<usize>) -> Result<(), Error> {
        let second = second.map(|i| root(TIMES[i]));
        self.s
            .set_second(S::sched_control_slot(), root(TIMES[first]), second)
    }
    fn bind(&mut self, who: usize, i: usize) -> Result<(), Error> {
        self.s.bind_sched(root(THREADS[who]), root(TIMES[i]))
    }
    /// The thread runs for `counts` from now, and the core's timer is
    /// looked at then.
    fn runs(&mut self, who: usize, counts: u64) {
        assert!(self.s.can_run(self.t[who]));
        self.s.begins(self.t[who]).unwrap();
        self.s.advance(self.s.now() + counts).unwrap();
        self.s.charge(self.t[who], counts).unwrap();
        self.s.expire(0).unwrap();
        self.s.check().unwrap();
    }
    fn until(&mut self, to: u64) {
        self.s.advance(to).unwrap();
        self.s.expire(0).unwrap();
        self.s.check().unwrap();
    }
    fn waits(&mut self, who: usize) -> Result<(), Error> {
        let bell = SlotAddr {
            via: None,
            index: BELLS[who],
        };
        self.s.wait_until(self.t[who], bell, FOREVER).map(|_| ())
    }
    fn rings(&mut self, who: usize) {
        self.s.signal(root(BELLS[who])).unwrap();
        self.s.check().unwrap();
    }
    fn receives(&mut self, who: usize) -> Result<Progress, Error> {
        let (door, card) = (root(DOORS[who]), root(CARDS[who]));
        self.s.recv(self.t[who], door, card, &[], Accept::ANY, BIG)
    }
    fn calls(&mut self, who: usize, server: usize) -> Result<Progress, Error> {
        let door = root(DOORS[server]);
        self.s.call(self.t[who], door, &[], &[], Accept::ANY, BIG)
    }
    fn answers(&mut self, who: usize) -> Result<(), Error> {
        self.s.reply(root(CARDS[who]), &[]).map(|_| ())
    }
    fn on(&self, who: usize) -> Option<ObjId> {
        self.s.sched_of(self.t[who])
    }
    /// The first is 10 in 100, the second 30 in 200, and the client
    /// has the pair.
    fn paired() -> W {
        let mut w = W::new();
        w.give(0, 10, 100).unwrap();
        w.give(1, 30, 200).unwrap();
        w.bind(0, 0).unwrap();
        w.link(0, Some(1)).unwrap();
        w.s.check().unwrap();
        w
    }
}

/// Used up, the first gives way to the second and the thread goes
/// on; it stays there when the first is filled, until it has waited;
/// and with both used up it is held until the earlier is filled.
#[test]
fn a_thread_goes_on_on_the_second_and_is_back_on_the_first_after_a_wait() {
    let mut w = W::paired();
    let (first, second) = (Some(w.time(0)), Some(w.time(1)));
    assert_eq!(w.on(0), first);
    w.runs(0, 10);
    assert_eq!(w.on(0), second);
    // Its period is over at 100: that moves nobody.
    w.runs(0, 5);
    w.until(120);
    assert_eq!(w.on(0), second);
    assert!(w.s.can_run(w.t[0]));
    // A wait does.
    w.waits(0).unwrap();
    assert_eq!(w.on(0), second);
    w.rings(0);
    assert_eq!(w.on(0), first);
    // The first again, to 130, then what is left of the second.
    w.runs(0, 10);
    assert_eq!(w.on(0), second);
    // A wait that ends while the first is used up changes nothing.
    w.waits(0).unwrap();
    w.rings(0);
    assert_eq!(w.on(0), second);
    w.runs(0, 25);
    // Both used up at 155. The second began at 10 and is filled at
    // 210, the first began at 120 and is filled at 220.
    assert!(!w.s.can_run(w.t[0]));
    assert_eq!(w.s.timer_of(0), Some(210));
    w.until(209);
    assert!(!w.s.can_run(w.t[0]));
    w.until(210);
    assert!(w.s.can_run(w.t[0]));
    assert_eq!(w.on(0), second);
}

/// With both used up the first is the one that is filled where its
/// period ends before the second's.
#[test]
fn a_held_thread_goes_on_on_whichever_is_filled_first() {
    let mut w = W::paired();
    w.runs(0, 10);
    w.runs(0, 30);
    assert!(!w.s.can_run(w.t[0]));
    assert_eq!(w.s.timer_of(0), Some(100));
    w.until(100);
    assert!(w.s.can_run(w.t[0]));
    assert_eq!(w.on(0), Some(w.time(0)));
    // The second had its period from 10 to 210 all the same.
    w.runs(0, 10);
    assert!(!w.s.can_run(w.t[0]));
    assert_eq!(w.s.timer_of(0), Some(200));
}

/// The pair is lent as one: down a chain of two servers the time
/// changes under whoever has it, and each answer brings back the
/// pair, on the first where that has time.
#[test]
fn a_pair_is_lent_and_comes_back_as_one() {
    let mut w = W::paired();
    let (first, second) = (Some(w.time(0)), Some(w.time(1)));
    // The servers receive on a time that is taken from them then.
    for who in [1, 2] {
        w.give(2, 5, 1000).unwrap();
        w.bind(who, 2).unwrap();
        assert_eq!(w.receives(who), Ok(Progress::Done));
        w.s.unbind_sched(root(TIMES[2])).unwrap();
    }
    w.runs(0, 4);
    w.calls(0, 1).unwrap();
    assert_eq!((w.on(0), w.on(1)), (None, first));
    w.runs(1, 6);
    assert_eq!(w.on(1), second);
    w.calls(1, 2).unwrap();
    assert_eq!((w.on(1), w.on(2)), (None, second));
    w.runs(2, 7);
    // The first is filled at 100 while the inner server runs, and is
    // taken by the answer, not before it.
    w.until(100);
    assert_eq!(w.on(2), second);
    w.answers(2).unwrap();
    w.s.check().unwrap();
    assert_eq!((w.on(2), w.on(1)), (None, first));
    w.runs(1, 10);
    assert_eq!(w.on(1), second);
    w.answers(1).unwrap();
    w.s.check().unwrap();
    assert_eq!((w.on(1), w.on(0)), (None, second));
    // Taken from the client by its first, whichever is current.
    assert_eq!(w.s.unbind_sched(root(TIMES[1])), Err(Error::NotMapped));
    w.s.unbind_sched(root(TIMES[0])).unwrap();
    w.s.check().unwrap();
    assert_eq!(w.on(0), None);
    assert_eq!(w.s.second_of(w.time(0)), None);
}

/// A thread that is deleted while it waits, on the second with the
/// first filled since: the end of its wait gives the pair back its
/// first, and neither of the two names the thread any more. The same
/// for a server the pair is lent to, whose caller gets it back (review
/// finding C-SC-21).
#[test]
fn a_thread_that_goes_while_it_waits_lets_go_of_the_pair() {
    let mut w = W::paired();
    w.runs(0, 10);
    assert_eq!(w.on(0), Some(w.time(1)));
    w.waits(0).unwrap();
    w.until(120);
    w.s.delete(root(THREADS[0]), BIG).unwrap();
    w.s.check().unwrap();
    // Free for another, and the link has ended with who had it.
    assert_eq!(w.s.second_of(w.time(0)), None);
    w.bind(1, 0).unwrap();
    w.bind(2, 1).unwrap();
    w.s.check().unwrap();

    let mut w = W::paired();
    w.give(2, 5, 1000).unwrap();
    w.bind(1, 2).unwrap();
    assert_eq!(w.receives(1), Ok(Progress::Done));
    w.s.unbind_sched(root(TIMES[2])).unwrap();
    w.calls(0, 1).unwrap();
    w.runs(1, 10);
    assert_eq!(w.on(1), Some(w.time(1)));
    w.waits(1).unwrap();
    w.until(120);
    w.s.delete(root(THREADS[1]), BIG).unwrap();
    w.s.check().unwrap();
    // The caller still waits: its card is there.
    assert_eq!(w.on(0), None);
    w.s.delete(root(CARDS[1]), BIG).unwrap();
    w.s.check().unwrap();
    assert_eq!(w.on(0), Some(w.time(0)));
}

/// A pair that is lent, with time in its first again. Taken back by its
/// first, or with its first deleted, the call of the thread that lent it
/// ends and nobody has either; with its second deleted the server goes
/// on with the first.
#[test]
fn a_lent_pair_loses_either_of_its_two() {
    for how in 0..3 {
        let mut w = W::paired();
        w.give(2, 5, 1000).unwrap();
        w.bind(1, 2).unwrap();
        assert_eq!(w.receives(1), Ok(Progress::Done));
        w.s.unbind_sched(root(TIMES[2])).unwrap();
        w.calls(0, 1).unwrap();
        w.runs(1, 10);
        assert_eq!(w.on(1), Some(w.time(1)));
        // The first has time again: the end of the call goes back to it.
        w.until(120);
        match how {
            0 => w.s.unbind_sched(root(TIMES[0])).unwrap(),
            n => drop(w.s.delete(root(TIMES[n - 1]), BIG).unwrap()),
        }
        w.s.check().unwrap();
        assert_eq!(w.on(0), None);
        // Only the second went: the server goes on with the first.
        let goes_on = how == 2;
        assert_eq!(w.s.wait_of(w.t[0]).is_some(), goes_on);
        assert_eq!(w.on(1), goes_on.then(|| w.time(0)));
    }
}

/// What a link asks of the two, and what is refused of a linked one.
#[test]
fn a_link_is_refused_where_it_cannot_be() {
    let mut w = W::new();
    let no = |r: Result<(), Error>, e: Error| assert_eq!(r, Err(e));
    no(w.link(0, Some(1)), Error::NotConfigured);
    w.give(0, 10, 100).unwrap();
    no(w.link(0, Some(1)), Error::NotConfigured);
    w.give(1, 30, 200).unwrap();
    no(w.link(0, Some(0)), Error::BadArgument);
    let control = S::sched_control_slot();
    w.s.configure_budget(control, root(TIMES[1]), 30, 200, 1)
        .unwrap();
    no(w.link(0, Some(1)), Error::BadArgument);
    w.give(1, 30, 200).unwrap();
    w.bind(0, 1).unwrap();
    no(w.link(0, Some(1)), Error::AlreadyMapped);
    w.s.unbind_sched(root(TIMES[1])).unwrap();
    // Neither may be a reserve, and WRITE is needed on each.
    w.s.set_reserve(root(THREADS[1]), Some(root(TIMES[1])))
        .unwrap();
    no(w.link(0, Some(1)), Error::AlreadyMapped);
    no(w.link(1, Some(0)), Error::AlreadyMapped);
    w.s.set_reserve(root(THREADS[1]), None).unwrap();
    w.s.copy(root(TIMES[1]), root(20), Rights::READ).unwrap();
    no(
        w.s.set_second(control, root(TIMES[0]), Some(root(20))),
        Error::NoRights,
    );
    no(
        w.s.set_second(control, root(20), Some(root(TIMES[0]))),
        Error::NoRights,
    );
    w.link(0, None).unwrap();
    w.bind(0, 0).unwrap();
    w.link(0, Some(1)).unwrap();
    w.give(2, 1, 100).unwrap();
    no(w.link(0, Some(2)), Error::AlreadyMapped);
    no(w.link(2, Some(1)), Error::AlreadyMapped);
    no(w.link(1, None), Error::BadArgument);
    // The second is nobody's to bind or to keep, and both stay on
    // their core.
    no(w.bind(1, 1), Error::AlreadyMapped);
    no(
        w.s.set_reserve(root(THREADS[1]), Some(root(TIMES[1]))),
        Error::AlreadyMapped,
    );
    for i in [0, 1] {
        no(
            w.s.configure_budget(control, root(TIMES[i]), 9, 100, 1),
            Error::AlreadyMapped,
        );
    }
    w.s.check().unwrap();
}

/// What ends a link: the call, no time in either, either going, the
/// first being unbound, its last holder going, and the first being
/// configured while nobody has it. New words for one of a pair that
/// somebody has do not.
#[test]
fn a_link_ends_with_what_it_was_made_for() {
    let linked = |w: &W, i: usize| w.s.second_of(w.time(i)).is_some();
    for on_second in [false, true] {
        for how in 0..9 {
            let mut w = W::paired();
            if on_second {
                w.runs(0, 10);
                assert_eq!(w.on(0), Some(w.time(1)));
            }
            let mut there = [true, true];
            match how {
                0 => w.link(0, None).unwrap(),
                1 => w.give(0, 0, 100).unwrap(),
                2 => w.give(1, 0, 100).unwrap(),
                3 | 4 => {
                    let i = how - 3;
                    there[i] = false;
                    w.s.delete(root(TIMES[i]), BIG).unwrap();
                }
                5 => w.s.unbind_sched(root(TIMES[0])).unwrap(),
                6 => {
                    w.s.delete(root(THREADS[0]), BIG).unwrap();
                }
                7 | 8 => {
                    w.give(how - 7, 12, 90).unwrap();
                    w.s.check().unwrap();
                    assert!(linked(&w, 0) && linked(&w, 1));
                    continue;
                }
                _ => panic!(),
            }
            w.s.check().unwrap();
            for i in [0, 1] {
                assert!(!there[i] || !linked(&w, i), "{how}");
            }
            // The thread is on the first where it had time and still
            // has it, and on nothing where the first went.
            if how < 3 || how == 4 {
                assert_eq!(w.on(0), Some(w.time(0)));
                assert_eq!(w.s.can_run(w.t[0]), how != 1 && !on_second);
            }
        }
    }
    // Linked before anybody had it, and given to another.
    let mut w = W::new();
    w.give(0, 10, 100).unwrap();
    w.give(1, 30, 200).unwrap();
    w.link(0, Some(1)).unwrap();
    w.give(0, 11, 100).unwrap();
    assert!(!linked(&w, 0) && !linked(&w, 1));
}

/// Whoever gets more time on either while it is held goes on.
#[test]
fn a_held_thread_goes_on_with_what_either_is_given() {
    for i in [0, 1] {
        let mut w = W::paired();
        w.runs(0, 10);
        w.runs(0, 30);
        assert!(!w.s.can_run(w.t[0]));
        w.s.configure_sched(S::sched_control_slot(), root(TIMES[i]), true)
            .unwrap();
        w.s.check().unwrap();
        assert!(w.s.can_run(w.t[0]));
        assert_eq!(w.on(0), Some(w.time(i)));
    }
}

/// Random calls and runs: the state holds after each, nothing breaks
/// inside, a thread that comes out of a wait is on the first of its
/// pair if that has time, and what happens includes what the rules
/// are about.
#[test]
fn random_calls_keep_the_pairs_whole() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut roll = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 20) % n
    };
    let (mut lent, mut deep, mut held, mut back, mut stays) = (0, 0, 0, 0, 0);
    let mut gone = 0;
    for _ in 0..600 {
        let mut w = W::new();
        for i in 0..4 {
            w.give(i, 1 + roll(12), 12 + roll(40)).unwrap();
        }
        w.bind(0, 0).unwrap();
        w.link(0, Some(1)).unwrap();
        for _ in 0..120 {
            let who = usize::try_from(roll(3)).unwrap();
            let i = usize::try_from(roll(4)).unwrap();
            let j = usize::try_from(roll(4)).unwrap();
            let waited = w.t.map(|t| w.s.wait_of(t).is_some());
            let able = w.s.can_run(w.t[who]);
            let ready = w.s.wait_of(w.t[who]).is_none();
            let done = match roll(24) {
                0..=6 if able => {
                    w.runs(who, 1 + roll(6));
                    Ok(())
                }
                0..=7 => {
                    let to = w.s.now() + roll(12);
                    w.until(to);
                    Ok(())
                }
                8 if able => w.waits(who),
                8 | 9 => {
                    w.rings(who);
                    Ok(())
                }
                10..=12 if ready && who != 0 => w.receives(who).map(|_| ()),
                10..=14 if able && who < 2 => w.calls(who, who + 1).map(|_| ()),
                10..=15 if who != 0 => w.answers(who),
                17 if who != 0 => w.answers(who),
                18 => w.link(i, (roll(4) != 0).then_some(j)),
                19 => w.bind(who, i),
                20 if roll(3) == 0 => w.s.unbind_sched(root(TIMES[i])),
                21 => w.give(i, roll(12), 12 + roll(40)),
                22 if roll(4) == 0 => {
                    let kept = roll(3) != 0;
                    w.s.set_reserve(root(THREADS[who]), kept.then_some(root(TIMES[i])))
                }
                23 if roll(6) == 0 => {
                    w.s.delete(root(TIMES[i]), BIG).unwrap();
                    w.s.check().unwrap();
                    w.s.retype(U, Kind::SchedContext, 0, &[root(TIMES[i])])
                        .map(|_| ())
                }
                // Rarely: a thread that goes, whatever it does.
                16 if roll(6) == 0 => {
                    gone += 1;
                    w.s.delete(root(THREADS[who]), BIG).unwrap();
                    w.s.check().unwrap();
                    w.begins(who);
                    Ok(())
                }
                _ => Ok(()),
            };
            assert_ne!(done, Err(Error::Internal));
            w.s.check().unwrap();
            for (n, t) in w.t.into_iter().enumerate() {
                let Some(at) = w.s.sched_of(t) else { continue };
                let Some((other, first, current)) = w.s.second_of(at) else {
                    continue;
                };
                assert!(current);
                let depth = w.s.lent_of(at).map_or(0, |(depth, _)| depth);
                lent += u32::from(depth == 1);
                deep += u32::from(depth == 2);
                held += u32::from(w.s.wait_of(t).is_none() && !w.s.can_run(t));
                if waited[n] && w.s.wait_of(t).is_none() && !first {
                    assert_eq!(w.s.left_of(other), Some(0));
                    stays += 1;
                }
                back += u32::from(waited[n] && w.s.wait_of(t).is_none() && first);
            }
        }
    }
    assert!(gone > 200, "{gone}");
    println!("lent {lent}, deep {deep}, held {held}, back {back}, stays {stays}");
    assert!(lent > 500 && deep > 50 && held > 500 && back > 300 && stays > 100);
    // The wait kinds the walk is about are there to be named.
    let _ = |w: Wait| matches!(w, Wait::Answering { .. });
}
