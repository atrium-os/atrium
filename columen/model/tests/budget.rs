//! Budgets: what is left of a SchedContext's time, and when it has
//! it again (kernel spec §8.2). Who runs and since when is the
//! cores' to say; here they say it by `begins` and `charge`.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{
    Accept, Error, Kind, ObjId, Progress, Rights, SlotAddr, SlotRef, State, Wait, Waited, FOREVER,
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
// And an endpoint and a Reply object.
const DOOR: u16 = 10;
const CARD: u16 = 11;

struct W {
    s: S,
    bx: ObjId,
    t: [ObjId; 3],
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
    s.retype(U, Kind::Endpoint, 0, &[at(DOOR)]).unwrap();
    s.retype(U, Kind::Reply, 0, &[at(CARD)]).unwrap();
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
        bx,
        s,
    }
}

impl W {
    fn time(&self, who: usize) -> ObjId {
        self.s.cap(self.at(TIMES[who])).unwrap().unwrap().obj
    }
    fn configure(&mut self, who: usize, budget: u64, period: u64, core: u8) -> Result<(), Error> {
        let control = S::sched_control_slot();
        let sched = self.at(TIMES[who]);
        self.s
            .configure_budget(control, sched, budget, period, core)
    }
}

/// Other words are no new budget (review finding C-B-10): a budget
/// changed to and fro is used up once a period, whatever core it is
/// moved to; more counts from the next period on; and one made less
/// than what was used is used up at once.
#[test]
fn a_budget_that_is_changed_goes_on_with_what_was_used_of_it() {
    let mut w = world();
    w.configure(0, 10, 40, 0).unwrap();
    w.s.begins(w.t[0]).unwrap();
    let mut ran = 0;
    for turn in 0..20u64 {
        w.s.advance(turn + 1).unwrap();
        if !w.s.charge(w.t[0], 1).unwrap() {
            ran += 1;
        }
        w.configure(0, 10 + (turn & 1), 40, u8::from(turn & 2 != 0))
            .unwrap();
        w.s.check().unwrap();
        if !w.s.can_run(w.t[0]) {
            break;
        }
        w.s.begins(w.t[0]).unwrap();
    }
    assert!((9..=11).contains(&ran), "{ran}");
    assert_eq!(w.s.filled_at(w.time(0)), Some(40));
    // More, with none left: none until that period ends, on the timer
    // of the core the time is on now.
    w.configure(0, 15, 100, 1).unwrap();
    assert!(!w.s.can_run(w.t[0]));
    assert_eq!((w.s.timer_of(0), w.s.timer_of(1)), (None, Some(40)));
    w.s.check().unwrap();
    // The period has ended, looked at or not: a budget is whole.
    w.s.advance(40).unwrap();
    w.configure(0, 4, 100, 1).unwrap();
    assert_eq!(w.s.left_of(w.time(0)), Some(4));
    assert_eq!(w.s.timer_of(1), None);
    w.s.check().unwrap();
}

/// What was used is counted against the smaller of the budget the
/// period began with and the new one: a larger one gives nothing
/// before the next period, so one budget and the next side by side
/// are never more than the earlier words and the new ones say.
#[test]
fn a_larger_budget_counts_from_the_next_period_and_a_smaller_at_once() {
    let mut w = world();
    let time = w.time(0);
    w.configure(0, 10, 40, 0).unwrap();
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.charge(w.t[0], 4), Ok(false));
    w.configure(0, 100, 400, 0).unwrap();
    assert_eq!(w.s.left_of(time), Some(6));
    // What the larger one would have given is not taken for used.
    w.configure(0, 50, 400, 0).unwrap();
    assert_eq!(w.s.left_of(time), Some(6));
    w.configure(0, 7, 40, 0).unwrap();
    assert_eq!(w.s.left_of(time), Some(3));
    w.configure(0, 100, 400, 0).unwrap();
    assert_eq!(w.s.left_of(time), Some(3));
    // No more than was used: none, there and then.
    w.configure(0, 4, 40, 0).unwrap();
    assert_eq!(
        (w.s.left_of(time), w.s.filled_at(time)),
        (Some(0), Some(40))
    );
    assert!(!w.s.can_run(w.t[0]));
    w.configure(0, 100, 400, 0).unwrap();
    assert_eq!(w.s.filled_at(time), Some(40));
    w.s.check().unwrap();
    // The next period is the new words' whole.
    w.s.advance(40).unwrap();
    assert_eq!(w.s.expire(0), Ok(1));
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.left_of(time), Some(100));
    assert_eq!(w.s.charge(w.t[0], 99), Ok(false));
    w.s.check().unwrap();
}

/// A budget above its period is refused, nought is a context with no
/// time, and the same words again change nothing: what is left is
/// not made whole by saying them twice.
#[test]
fn a_budget_is_set_whole_and_the_same_words_again_change_nothing() {
    let mut w = world();
    assert_eq!(w.configure(0, 11, 10, 0), Err(Error::BadArgument));
    assert_eq!(w.configure(0, 10, FOREVER, 0), Err(Error::BadArgument));
    assert_eq!(w.s.slice_of(w.time(0)), None);
    w.configure(0, 10, 40, 0).unwrap();
    assert_eq!(w.s.slice_of(w.time(0)), Some((10, 40)));
    assert_eq!(w.s.left_of(w.time(0)), Some(10));
    assert!(w.s.can_run(w.t[0]));
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.charge(w.t[0], 4), Ok(false));
    assert_eq!(w.s.left_of(w.time(0)), Some(6));
    let before = w.s.clone();
    w.configure(0, 10, 40, 0).unwrap();
    assert!(w.s == before);
    // Other words: what was used is used of these too.
    w.configure(0, 9, 40, 0).unwrap();
    assert_eq!(w.s.left_of(w.time(0)), Some(5));
    // Taking the time forgets the period.
    w.configure(0, 0, 40, 0).unwrap();
    assert!(!w.s.can_run(w.t[0]));
    assert_eq!(w.s.timer_of(0), None);
    w.configure(0, 9, 40, 0).unwrap();
    assert_eq!(w.s.left_of(w.time(0)), Some(9));
    // Time without an end again, as before budgets.
    let sched = w.at(TIMES[0]);
    w.s.configure_sched(S::sched_control_slot(), sched, true)
        .unwrap();
    assert_eq!(w.s.slice_of(w.time(0)), None);
    assert!(w.s.can_run(w.t[0]));
    assert_eq!(w.s.charge(w.t[0], 1_000_000), Ok(false));
    w.s.check().unwrap();
}

/// A budget that ends before its period: the thread cannot run, the
/// count at which the period ends is on the core's timer, and the
/// look at that count fills the budget. The next period starts when
/// the thread next runs, not where the last one ended.
#[test]
fn a_context_out_of_time_has_its_budget_again_when_its_period_ends() {
    let mut w = world();
    w.configure(0, 10, 40, 1).unwrap();
    w.s.advance(100).unwrap();
    w.s.begins(w.t[0]).unwrap();
    w.s.advance(107).unwrap();
    assert_eq!(w.s.charge(w.t[0], 7), Ok(false));
    assert_eq!(w.s.timer_of(1), None);
    w.s.advance(110).unwrap();
    assert_eq!(w.s.charge(w.t[0], 3), Ok(true));
    assert!(!w.s.can_run(w.t[0]));
    assert_eq!(w.s.filled_at(w.time(0)), Some(140));
    assert_eq!((w.s.timer_of(1), w.s.timer_of(0)), (Some(140), None));
    w.s.check().unwrap();
    // Before the count a look fills nothing.
    w.s.advance(139).unwrap();
    assert_eq!(w.s.expire(1), Ok(0));
    assert!(!w.s.can_run(w.t[0]));
    w.s.advance(150).unwrap();
    assert_eq!(w.s.expire(1), Ok(1));
    assert!(w.s.can_run(w.t[0]));
    assert_eq!(w.s.left_of(w.time(0)), Some(10));
    assert_eq!(w.s.timer_of(1), None);
    // It runs again at 190: that period ends at 230.
    w.s.advance(190).unwrap();
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.charge(w.t[0], 10), Ok(true));
    assert_eq!(w.s.filled_at(w.time(0)), Some(230));
    w.s.check().unwrap();
}

/// A budget that is its period, or one that ends when its period has
/// ended too, is whole again at once: the thread leaves the core and
/// can run, which is round robin among threads alike.
#[test]
fn a_budget_that_ends_with_its_period_is_whole_again_at_once() {
    let mut w = world();
    w.configure(0, 10, 10, 0).unwrap();
    w.s.begins(w.t[0]).unwrap();
    w.s.advance(10).unwrap();
    assert_eq!(w.s.charge(w.t[0], 10), Ok(true));
    assert!(w.s.can_run(w.t[0]));
    assert_eq!(w.s.left_of(w.time(0)), Some(10));
    assert_eq!(w.s.timer_of(0), None);
    assert_eq!(w.s.owes(w.time(0)), Some(0));
    w.s.check().unwrap();
}

/// What a thread runs past the end of its budget comes off the
/// next periods' (review finding C-B-11): part of a budget makes the
/// next one smaller, and what is a budget or more is paid by whole
/// periods in which it does not run.
#[test]
fn what_is_run_past_a_budget_comes_off_the_next_ones() {
    let mut w = world();
    let s = w.time(0);
    w.configure(0, 10, 40, 0).unwrap();
    w.s.begins(w.t[0]).unwrap();
    w.s.advance(13).unwrap();
    assert_eq!(w.s.charge(w.t[0], 13), Ok(true));
    assert_eq!((w.s.left_of(s), w.s.owes(s)), (Some(0), Some(3)));
    w.s.advance(40).unwrap();
    assert_eq!(w.s.expire(0), Ok(1));
    assert_eq!((w.s.left_of(s), w.s.owes(s)), (Some(7), Some(0)));
    // The period starts with what the budget was filled to, and what
    // was owed counts as used of it if the budget is changed.
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.left_of(s), Some(7));
    w.configure(0, 5, 40, 0).unwrap();
    assert_eq!(w.s.left_of(s), Some(2));
    w.configure(0, 10, 40, 0).unwrap();
    assert_eq!(w.s.left_of(s), Some(2));
    // 23 too many, noticed when the period (40 to 80) has ended: the
    // next two go by, and the third has 7.
    w.s.advance(100).unwrap();
    assert_eq!(w.s.charge(w.t[0], 25), Ok(true));
    assert_eq!((w.s.left_of(s), w.s.owes(s)), (Some(0), Some(13)));
    assert_eq!(w.s.filled_at(s), Some(140));
    assert!(!w.s.can_run(w.t[0]));
    w.s.check().unwrap();
    w.s.advance(140).unwrap();
    assert_eq!(w.s.expire(0), Ok(1));
    assert_eq!((w.s.owes(s), w.s.filled_at(s)), (Some(3), Some(180)));
    // Other words forgive nothing: a budget of 20 has 17 in the next.
    w.configure(0, 20, 40, 0).unwrap();
    assert_eq!((w.s.left_of(s), w.s.owes(s)), (Some(0), Some(3)));
    w.s.advance(180).unwrap();
    assert_eq!(w.s.expire(0), Ok(1));
    assert_eq!((w.s.left_of(s), w.s.owes(s)), (Some(17), Some(0)));
    // Nor where no period runs, and before anything has looked.
    w.configure(0, 10, 40, 0).unwrap();
    assert_eq!(w.s.left_of(s), Some(7));
    w.configure(0, 3, 40, 0).unwrap();
    assert_eq!((w.s.left_of(s), w.s.owes(s)), (Some(0), Some(0)));
    assert_eq!(w.s.filled_at(s), Some(220));
    w.s.check().unwrap();
    // Taking the time forgets it, as it forgets the period.
    w.s.advance(230).unwrap();
    assert_eq!(w.s.expire(0), Ok(1));
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.charge(w.t[0], 8), Ok(true));
    assert_eq!(w.s.owes(s), Some(5));
    w.configure(0, 0, 0, 0).unwrap();
    assert_eq!(w.s.owes(s), Some(0));
    w.configure(0, 3, 40, 0).unwrap();
    assert_eq!(w.s.left_of(s), Some(3));
    w.s.check().unwrap();
}

/// The processor was somebody else's in the middle of a budget: the
/// thread pays back no more than the bound, and has the next period
/// (review finding C-B-14). Up to the bound everything is owed.
#[test]
fn a_stall_costs_no_more_than_the_period_it_falls_in() {
    let mut w = world();
    let s = w.time(0);
    w.s.owe_at_most(3);
    w.configure(0, 10, 40, 0).unwrap();
    for (from, ran, owed) in [(0, 13, 3), (40, 35, 3), (80, 9, 2)] {
        let before = w.s.forgiven();
        let had = w.s.left_of(s).unwrap();
        w.s.begins(w.t[0]).unwrap();
        w.s.advance(from + ran).unwrap();
        assert_eq!(w.s.charge(w.t[0], ran), Ok(true));
        assert_eq!(w.s.owes(s), Some(owed));
        assert_eq!(w.s.forgiven() - before, ran - had - owed);
        w.s.advance(from + 40).unwrap();
        assert_eq!(w.s.expire(0), Ok(1));
        assert_eq!(w.s.left_of(s), Some(10 - owed));
        w.s.check().unwrap();
    }
    assert_eq!(w.s.forgiven(), 25);
    assert_eq!(w.s.forgiven_on(s), Some(25));
}

/// Other words given after a period has ended and before anything
/// looked at the timer: what was owed is owed.
#[test]
fn other_words_after_the_period_forgive_nothing_owed() {
    let mut w = world();
    let s = w.time(0);
    w.configure(0, 10, 40, 0).unwrap();
    w.s.begins(w.t[0]).unwrap();
    w.s.advance(14).unwrap();
    assert_eq!(w.s.charge(w.t[0], 14), Ok(true));
    w.s.advance(41).unwrap();
    w.configure(0, 9, 40, 0).unwrap();
    assert_eq!((w.s.left_of(s), w.s.owes(s)), (Some(5), Some(0)));
    assert!(w.s.can_run(w.t[0]));
    w.s.check().unwrap();
}

/// In every order of running, resting, looking late and running over:
/// at each count all that was run since the first period began is at
/// most a budget for each period, with what is owed; the periods
/// begin at least a period apart; and so between any two of them no
/// more is run than their budgets and the longest overrun.
#[test]
fn over_any_periods_no_more_is_run_than_their_budgets_and_one_overrun() {
    windows(false);
}

/// The same while the time goes from hand to hand between the turns:
/// taken from its thread and given to that one or another, made a
/// thread's reserve and cleared, lent over a call, and brought back by
/// the answer or called back. The budget, its period and what is owed
/// are the context's: no way round begins a period or forgives a debt
/// (review finding C-B-13).
#[test]
fn time_that_goes_from_hand_to_hand_is_no_new_budget() {
    windows(true);
}

/// What the time went through in [`hand_on`].
#[derive(Default, Debug)]
struct Hands {
    bound: u32,
    reserve: u32,
    lent: u32,
    answered: u32,
    called_back: u32,
    owing: u32,
    within: u32,
}

/// The first SchedContext goes to another hand than it is in.
fn hand_on(w: &mut W, how: u64, to: usize, hands: &mut Hands) {
    let (s, time) = (w.time(0), w.at(TIMES[0]));
    let holder = holder(w);
    hands.owing += u32::from(w.s.owes(s) > Some(0));
    hands.within += u32::from(w.s.period_of(s).is_some_and(|(runs, _)| runs));
    if w.s.lent_of(s).is_some() {
        if how == 0 {
            // The server answers.
            let server = w.t[holder.unwrap()];
            w.s.reply(w.at(CARD), &[]).unwrap();
            assert!(!w.s.can_run(server));
            hands.answered += 1;
        } else {
            w.s.unbind_sched(time).unwrap();
            hands.called_back += 1;
        }
        return;
    }
    // One that can run calls another.
    let calls = holder
        .filter(|h| *h != to && w.s.can_run(w.t[*h]) && w.s.reserve_of(w.t[*h]).is_none())
        .filter(|_| how == 0);
    if let Some(caller) = calls {
        let (caller, server) = (w.t[caller], w.t[to]);
        w.s.recv(server, w.at(DOOR), w.at(CARD), &[], Accept::ANY, 9)
            .unwrap();
        w.s.call(caller, w.at(DOOR), &[], &[], Accept::ANY, 9)
            .unwrap();
        assert_eq!(w.s.sched_of(server), Some(s));
        hands.lent += 1;
        return;
    }
    if holder.is_some() {
        w.s.unbind_sched(time).unwrap();
    }
    let thread = root(THREADS[to]);
    if how == 1 {
        w.s.set_reserve(thread, Some(time)).unwrap();
        hands.reserve += 1;
    } else {
        w.s.bind_sched(thread, time).unwrap();
        hands.bound += 1;
    }
}

/// Which thread has the first SchedContext.
fn holder(w: &W) -> Option<usize> {
    let s = w.time(0);
    (0..3).find(|i| w.s.sched_of(w.t[*i]) == Some(s))
}

fn windows(handed: bool) {
    const BUDGET: u64 = 4;
    const PERIOD: u64 = 10;
    let mut worst = 0;
    let mut skipped = 0;
    let mut hands = Hands::default();
    for seed in 1..=400u64 {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut pick = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut w = world();
        let s = w.time(0);
        if handed {
            for who in [1, 2] {
                w.s.unbind_sched(w.at(TIMES[who])).unwrap();
            }
        }
        w.configure(0, BUDGET, PERIOD, 0).unwrap();
        // In every other world nobody runs over, so that no overrun
        // hides a budget given twice.
        let exact = seed % 2 == 0;
        let (mut now, mut ran, mut most) = (0u64, 0u64, 0u64);
        // For each period: when it began and what had been run.
        let mut starts: Vec<(u64, u64)> = Vec::new();
        for _ in 0..60 {
            if handed && pick(3) == 0 {
                let to = usize::try_from(pick(3)).unwrap();
                hand_on(&mut w, pick(3), to, &mut hands);
                w.s.check().unwrap();
            }
            let t = holder(&w).map(|i| w.t[i]);
            if let Some(t) = t.filter(|t| w.s.can_run(*t)) {
                // It runs, by itself a little, or to its budget's end
                // and past it.
                let left = w.s.left_of(s).unwrap();
                w.s.begins(t).unwrap();
                let begun = w.s.left_of(s).unwrap();
                let whole = starts.last().is_none_or(|l| now >= l.0 + PERIOD);
                assert!(!whole || begun >= BUDGET / 2, "{begun}");
                if starts.last().is_none_or(|l| now >= l.0 + PERIOD) {
                    starts.push((now, ran));
                }
                let runs = match pick(3) {
                    0 => 1 + pick(BUDGET),
                    1 => begun,
                    _ if exact => begun,
                    _ => begun + pick(9),
                };
                now += runs;
                w.s.advance(now).unwrap();
                w.s.charge(t, runs).unwrap();
                ran += runs;
                most = most.max(runs.saturating_sub(begun));
                assert!(left > 0);
            } else {
                now += 1 + pick(4);
                w.s.advance(now).unwrap();
                let before = w.s.owes(s).unwrap();
                w.s.expire(0).unwrap();
                skipped += u64::from(before >= BUDGET && w.s.filled_at(s) > Some(now));
            }
            if pick(4) == 0 {
                now += pick(15);
                w.s.advance(now).unwrap();
            }
            w.s.check().unwrap();
        }
        for (i, a) in starts.iter().enumerate() {
            for (n, b) in (1u64..).zip(&starts[i + 1..]) {
                assert!(b.0 - a.0 >= n * PERIOD);
                let time = b.0 - a.0;
                let over = (b.1 - a.1).saturating_sub(n.max(time / PERIOD) * BUDGET);
                assert!(over <= most, "world {seed}: {starts:?}");
                worst = worst.max(over);
            }
        }
    }
    assert!(worst > 0 && skipped > 50, "{worst} {skipped}");
    let Hands {
        bound,
        reserve,
        lent,
        answered,
        called_back,
        owing,
        within,
    } = hands;
    let least = [bound, reserve, lent, answered, called_back, owing, within];
    assert!(!handed || least.iter().all(|n| *n > 100), "{hands:?}");
}

/// A thread that did not run through several periods has one budget
/// when it runs again, not theirs summed; and one that comes back
/// within its period has what it left.
#[test]
fn a_thread_that_did_not_run_has_one_budget_and_no_more() {
    let mut w = world();
    w.configure(0, 10, 40, 0).unwrap();
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.charge(w.t[0], 4), Ok(false));
    // Back within the period: 6 left, the period still ends at 40.
    w.s.advance(20).unwrap();
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.left_of(w.time(0)), Some(6));
    assert_eq!(w.s.charge(w.t[0], 6), Ok(true));
    assert_eq!(w.s.filled_at(w.time(0)), Some(40));
    w.s.advance(400).unwrap();
    assert_eq!(w.s.expire(0), Ok(1));
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.left_of(w.time(0)), Some(10));
    // And one that left something and stayed away past the period.
    assert_eq!(w.s.charge(w.t[0], 9), Ok(false));
    w.s.advance(1000).unwrap();
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.left_of(w.time(0)), Some(10));
    // The period it runs in began when it ran, at 1000: it is on no
    // grid counted from the periods before.
    assert_eq!(w.s.charge(w.t[0], 10), Ok(true));
    assert_eq!(w.s.filled_at(w.time(0)), Some(1040));
    w.s.check().unwrap();
}

/// One look fills budgets and ends waits together, the earliest
/// first and a bounded number: a context out of time is on the timer
/// like a wait.
#[test]
fn a_look_fills_budgets_and_ends_waits_in_one_order_and_bound() {
    assert_eq!(MOST_EXPIRED, 2);
    let mut w = world();
    for (who, period) in [(0, 30), (1, 40)] {
        w.configure(who, 5, period, 0).unwrap();
        w.s.begins(w.t[who]).unwrap();
        assert_eq!(w.s.charge(w.t[who], 5), Ok(true));
    }
    assert_eq!(w.waits(2, 35), Ok(Waited::Waits));
    assert_eq!(w.s.timer_of(0), Some(30));
    w.s.advance(50).unwrap();
    assert_eq!(w.s.expire(0), Ok(2));
    assert!(w.s.can_run(w.t[0]));
    assert!(!w.waiting(2));
    assert!(!w.s.can_run(w.t[1]));
    assert_eq!(w.s.timer_of(0), Some(40));
    assert_eq!(w.s.expire(0), Ok(1));
    assert!(w.s.can_run(w.t[1]));
    w.s.check().unwrap();
}

/// A context out of time that is unbound, bound to another thread or
/// deleted: it stays out of time until its period ends, whoever has
/// it, and a deleted one leaves nothing on the timer.
#[test]
fn being_out_of_time_is_the_contexts_whoever_is_bound_to_it() {
    let mut w = world();
    w.configure(0, 5, 30, 0).unwrap();
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.charge(w.t[0], 5), Ok(true));
    let (first, second) = (w.at(TIMES[0]), w.at(TIMES[1]));
    w.s.unbind_sched(first).unwrap();
    w.s.unbind_sched(second).unwrap();
    w.s.bind_sched(root(THREADS[1]), first).unwrap();
    assert!(!w.s.can_run(w.t[1]));
    assert_eq!(w.s.timer_of(0), Some(30));
    w.s.check().unwrap();
    let mut gone = w.s.clone();
    gone.delete(first, 64).unwrap();
    assert_eq!(gone.timer_of(0), None);
    gone.check().unwrap();
    w.s.advance(30).unwrap();
    assert_eq!(w.s.expire(0), Ok(1));
    assert!(w.s.can_run(w.t[1]));
    w.s.check().unwrap();
}

/// A context that is out of time and is charged again (the core that
/// ran its thread counted after another core had run it out) keeps
/// its place on the timer.
#[test]
fn a_context_out_of_time_that_is_charged_again_keeps_its_place() {
    let mut w = world();
    w.configure(0, 5, 30, 0).unwrap();
    w.s.begins(w.t[0]).unwrap();
    assert_eq!(w.s.charge(w.t[0], 5), Ok(true));
    assert_eq!(w.waits(1, 30), Ok(Waited::Waits));
    assert_eq!(w.waits(2, 30), Ok(Waited::Waits));
    assert_eq!(w.s.charge(w.t[0], 1), Ok(true));
    w.s.check().unwrap();
    w.s.advance(30).unwrap();
    assert_eq!(w.s.expire(0), Ok(2));
    assert!(w.s.can_run(w.t[0]));
    assert!(!w.waiting(1) && w.waiting(2));
    w.s.check().unwrap();
}

/// A thread that runs out of time gives its revoke up, as one that is
/// suspended does: a period is as long as SchedControl chose, and
/// nothing stays marked for it (review finding C-B-3).
#[test]
fn a_thread_out_of_time_gives_up_its_revoke() {
    let mut w = world();
    w.configure(0, 5, 30, 0).unwrap();
    w.s.begins(w.t[0]).unwrap();
    w.s.copy_owner(root(SPACE), root(7), Rights::ALL).unwrap();
    w.s.copy(root(7), root(8), Rights::READ).unwrap();
    w.s.copy(root(7), root(9), Rights::READ).unwrap();
    assert_eq!(w.s.revoke_as(w.t[0], root(7), 1), Ok(Progress::Preempted));
    assert_eq!(w.s.revoker(root(7)), Some(w.t[0]));
    // Something of the budget left: the revoke is the thread's.
    assert_eq!(w.s.charge(w.t[0], 4), Ok(false));
    assert_eq!(w.s.revoker(root(7)), Some(w.t[0]));
    w.s.check().unwrap();
    assert_eq!(w.s.charge(w.t[0], 1), Ok(true));
    assert_eq!(w.s.revoker(root(7)), None);
    w.s.check().unwrap();
    // Derivation is free again.
    assert_eq!(w.s.copy(root(7), root(10), Rights::READ), Ok(()));
}
