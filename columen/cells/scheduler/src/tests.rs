//! The books against what the small kernel was told, counted a second
//! time and in another way.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
extern crate std;

use super::*;
use columen_abi::ObjectType;
use columen_small::{object, place, Id, Small, Time, CLIENTS};
use std::boxed::Box;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::vec::Vec;
use std::{assert, assert_eq, vec};

const HERE: u32 = 1;
const CONTROL: u32 = 2;
const FIRST: u32 = 10;
/// Where the askers have their copies.
const THEIRS: u32 = 1000;
const BOUNDS: Bounds = Bounds {
    least: 10,
    deadline: 10_000,
    shared: 1000,
    background: 100,
};
/// Two cores: a quarter of the first is out, and half of the second.
/// There is a third, which does not run.
const SPOKEN: [u32; 3] = [26, 50, 100];
const ROOM: [u32; 2] = [74, 50];

/// Words a context had, from when, and until when if it has them no
/// more.
#[derive(Clone, Copy, Debug)]
struct Had {
    context: Id,
    badge: u64,
    time: Time,
    until: Option<u64>,
}

struct Bench {
    gate: &'static Small,
    now: &'static Cell<u64>,
    scheduler: Scheduler<'static, Small>,
    contexts: Vec<Id>,
    /// Whose each context is, if it is a deadline.
    whose: BTreeMap<Id, u64>,
    had: Vec<Had>,
    next: u32,
}

fn leak<T>(t: T) -> &'static mut T {
    Box::leak(Box::new(t))
}

fn asker(number: u32, most: u8, parts: u8) -> u64 {
    Asker::new(number, &Class::ALL, most, parts).badge()
}

impl Bench {
    fn new(seed: u64, rows: usize) -> Bench {
        let gate: &'static Small = leak(Small::new(seed));
        gate.root.set(CLIENTS);
        let here = |n| place(CLIENTS, n);
        gate.hang(here(HERE), CLIENTS, 0, false, None);
        let control = gate.fresh(object(ObjectType::SchedControl, 0, 0, None));
        gate.hang(here(CONTROL), control, 0, false, None);
        let mut contexts = Vec::new();
        for n in 0..rows as u32 {
            let id = gate.fresh(object(ObjectType::SchedContext, 0, 0, None));
            gate.hang(here(FIRST + n), id, 0, true, None);
            contexts.push(id);
        }
        let now: &'static Cell<u64> = leak(Cell::new(1_000_000));
        let own = Own {
            root: Cap::at(SlotAddr::root(HERE)),
            control: Cap::at(SlotAddr::root(CONTROL)),
            endpoint: Cap::at(SlotAddr::root(3)),
            reply: Cap::at(SlotAddr::root(4)),
            first: FIRST,
            spoken: &SPOKEN,
            bounds: BOUNDS,
            now: leak(|| now.get()),
        };
        Bench {
            gate,
            now,
            scheduler: Scheduler::over(Kernel::new(gate), own, leak(vec![Row::EMPTY; rows])),
            contexts,
            whose: BTreeMap::new(),
            had: Vec::new(),
            next: THEIRS,
        }
    }

    fn time(&self, context: Id) -> Time {
        self.gate.objects.borrow()[&context].time
    }

    /// Ask, take the copy as the kernel would, and look at everything.
    fn say(&mut self, badge: u64, label: u16, said: &[u64]) -> (u16, Vec<u64>) {
        let mut words = [0; WORDS];
        for (to, from) in words.iter_mut().zip(said) {
            *to = *from;
        }
        let before: Vec<Time> = self.contexts.iter().map(|c| self.time(*c)).collect();
        let answer = self.scheduler.handle(&Request {
            badge,
            label,
            count: said.len(),
            words,
        });
        if label == ASK && answer.label != REFUSED && answer.label != LIMIT {
            // Which context it became shows in what changed.
            let mut news = self.contexts.iter().zip(&before);
            let new = news.find(|(c, b)| self.time(**c) != **b).map(|(c, _)| *c);
            if let Some(new) = new {
                self.whose.remove(&new);
                if said[1] == Class::Deadline.raw() {
                    self.whose.insert(new, badge);
                }
            }
        }
        for (context, before) in self.contexts.iter().zip(before) {
            let after = self.time(*context);
            if (after.budget, after.period) == (before.budget, before.period) {
                continue;
            }
            for had in self.had.iter_mut().filter(|h| h.context == *context) {
                had.until.get_or_insert(self.now.get());
            }
            if let (Some(badge), 1..) = (self.whose.get(context), after.budget) {
                self.had.push(Had {
                    context: *context,
                    badge: *badge,
                    time: after,
                    until: None,
                });
            }
        }
        assert_eq!(answer.gift.is_some(), label == ASK && answer.label == DONE);
        if let Some(slot) = answer.gift {
            assert_eq!(slot.cnode(), None);
            let from = place(CLIENTS, slot.index());
            let context = self.gate.cap(from).unwrap().object;
            self.next += 1;
            let to = place(CLIENTS, self.next);
            self.gate.hang(to, context, 0, false, Some(from));
        }
        self.look();
        (answer.label, answer.words().to_vec())
    }

    /// The parts of a core that are out, and were within the last
    /// period of what had them: of one asker, or of all.
    fn out(&self, core: u32, badge: Option<u64>) -> u32 {
        let now = self.now.get();
        let counts = |h: &&Had| {
            h.time.core == core
                && badge.is_none_or(|b| b == h.badge)
                && h.until.is_none_or(|until| until + h.time.period > now)
        };
        let of = |h: &Had| (h.time.budget * 100).div_ceil(h.time.period) as u32;
        self.had.iter().filter(counts).map(of).sum()
    }

    fn look(&mut self) {
        let now = self.now.get();
        let past = |h: &Had| h.until.is_some_and(|until| until + h.time.period <= now);
        self.had.retain(|h| !past(h));
        for core in 0..2u32 {
            assert!(self.out(core, None) <= ROOM[core as usize]);
            let (all, _) = self.scheduler.taken(core, 0, now);
            assert!(self.out(core, None) <= all, "the books say less");
            for badge in self.whose.values() {
                let most = Asker::from_badge(*badge).unwrap().parts;
                assert!(self.out(core, Some(*badge)) <= u32::from(most));
            }
        }
        // What is nobody's has no time, no thread and no copy.
        for (n, row) in self.scheduler.rows.iter().enumerate() {
            if matches!(row.stage, Stage::Free | Stage::Resting) {
                let time = self.time(self.contexts[n]);
                assert_eq!((time.budget, time.bound), (0, 0));
                assert_eq!(self.copies(n), 0);
            }
        }
    }

    fn copies(&self, n: usize) -> usize {
        let caps = self.gate.caps.borrow();
        let of = |c: &&columen_small::Capability| c.object == self.contexts[n];
        caps.values().filter(of).count() - 1
    }

    /// End it, in however many steps.
    fn end(&mut self, badge: u64, name: u64) {
        for _ in 0..1000 {
            match self.say(badge, END, &[name]) {
                (DONE, left) if left == [0] => return,
                (DONE | FAILED, _) => {}
                other => panic!("{other:?}"),
            }
        }
        panic!("it does not end");
    }

    fn deadline(&mut self, badge: u64, name: u64, budget: u64, period: u64, core: u64) -> u16 {
        self.say(badge, ASK, &[name, 0, budget, period, core]).0
    }

    /// The asker's parts of the core and the free ones.
    fn parts(&mut self, badge: u64, core: u64) -> [u64; 2] {
        let (label, words) = self.say(badge, STATE, &[core]);
        assert_eq!(label, DONE);
        [words[0], words[1]]
    }
}

#[test]
fn a_badge_says_who_and_what_for() {
    let audio = Asker::new(7, &[Class::Deadline], 3, 40);
    assert_eq!(audio.badge(), 7 << 32 | 40 << 16 | 3 << 8 | 1);
    assert_eq!(Asker::from_badge(audio.badge()), Some(audio));
    assert!(audio.may(Class::Deadline) && !audio.may(Class::Shared));
    assert!(!audio.may(Class::Background));
    // Nobody's number, a class there is not, and bits with no meaning.
    for wrong in [40 << 16 | 3 << 8 | 1, 7 << 32 | 8, 7 << 32 | 1 << 24] {
        assert_eq!(Asker::from_badge(wrong), None);
    }
    for class in Class::ALL {
        assert_eq!(Class::from_raw(class.raw()), Some(class));
    }
    assert_eq!(Class::from_raw(3), None);
}

#[test]
fn the_bounds_follow_the_counter() {
    let b = Bounds::of(3_000_000_000);
    assert_eq!((b.least, b.deadline), (60_000, 300_000_000));
    assert_eq!((b.shared, b.background), (30_000_000, 6_000_000));
    // Whatever rate is told, there are times that fit.
    for rate in [1, 1000, u64::MAX] {
        let b = Bounds::of(rate);
        assert!(b.least != 0 && b.hold(Class::Background, b.least, b.least));
    }
}

#[test]
fn parts_are_rounded_up_and_never_wrap() {
    assert_eq!(parts(1, 100), 1);
    assert_eq!(parts(1, 101), 1);
    assert_eq!(parts(1, 99), 2);
    assert_eq!(parts(1, u64::MAX), 1);
    assert_eq!(parts(u64::MAX, u64::MAX), 100);
    assert_eq!(parts(0, 5), 0);
    assert_eq!(parts(u64::MAX, 1), u32::MAX);
    assert_eq!(parts(1, 0), u32::MAX);
}

#[test]
fn a_time_is_asked_for_changed_and_ended() {
    let mut b = Bench::new(1, 4);
    let audio = asker(1, 2, 60);
    let asked = b.say(audio, ASK, &[5, 0, 200, 1000, 1]);
    assert_eq!(asked, (DONE, vec![1, 0]));
    let first = b.contexts[0];
    let time = |budget, period, core, bound| Time {
        budget,
        period,
        core,
        bound,
    };
    assert_eq!(b.time(first), time(200, 1000, 1, 0));
    assert_eq!(b.say(audio, STATE, &[1]), (DONE, vec![20, 30, 1, 3, 3]));
    assert_eq!(b.say(audio, STATE, &[0]), (DONE, vec![0, 74, 1, 3, 3]));

    // The old one counts until its period has gone by.
    assert_eq!(b.say(audio, CHANGE, &[5, 250, 1000]), (DONE, vec![0]));
    assert_eq!(b.time(first), time(250, 1000, 1, 0));
    assert_eq!(b.parts(audio, 1), [45, 5]);
    assert_eq!(b.say(audio, CHANGE, &[5, 10, 1000]).0, LIMIT);
    b.now.set(b.now.get() + 999);
    assert_eq!(b.parts(audio, 1), [45, 5]);
    b.now.set(b.now.get() + 1);
    assert_eq!(b.parts(audio, 1), [25, 25]);

    // It is bound to one thread and lent to another, and copied on.
    b.gate
        .objects
        .borrow_mut()
        .get_mut(&first)
        .unwrap()
        .time
        .bound = 2;
    let copy = place(CLIENTS, b.next);
    b.gate
        .hang(place(CLIENTS, 5000), first, 0, false, Some(copy));
    assert_eq!(b.say(audio, END, &[5]), (DONE, vec![0]));
    assert_eq!(b.say(audio, END, &[5]).0, REFUSED);
    assert_eq!(b.say(audio, CHANGE, &[5, 250, 1000]).0, REFUSED);
    // Its number is free, and what it had is not.
    assert_eq!(b.say(audio, STATE, &[1]), (DONE, vec![25, 25, 1, 3, 3]));
    assert_eq!(b.deadline(audio, 5, 250, 1000, 1), DONE);
    assert_eq!(b.deadline(audio, 6, 10, 1000, 0), LIMIT);
    b.now.set(b.now.get() + 1000);
    assert_eq!(b.say(audio, STATE, &[1]), (DONE, vec![25, 25, 1, 3, 3]));
}

/// The kernel gives a whole budget whenever the words change.
#[test]
fn nobody_gets_more_by_asking_again_and_again() {
    let mut b = Bench::new(2, 8);
    let audio = asker(1, 8, 60);
    let mut whole = 0;
    let begun = b.now.get();
    let mut had = Time::default();
    for n in 0..4000u64 {
        b.now.set(b.now.get() + 10);
        b.deadline(audio, 1, 300, 1000, 0);
        b.say(audio, CHANGE, &[1, 299 + n % 2, 1000]);
        for context in b.contexts.clone() {
            let time = b.time(context);
            if time.budget != 0 && time != had {
                whole += time.budget;
                had = time;
            }
        }
        if n % 7 == 0 && b.scheduler.find(audio, 1).is_some() {
            b.end(audio, 1);
            had = Time::default();
        }
    }
    let gone = b.now.get() - begun;
    assert!(whole >= gone / 5, "{whole} of {gone}: nothing was tried");
    assert!(whole <= gone * 60 / 100 + 600, "{whole} of {gone}");
}

#[test]
fn what_is_no_call_changes_nothing() {
    let mut b = Bench::new(3, 4);
    let audio = Asker::new(1, &[Class::Deadline], 4, 75).badge();
    let any = asker(2, 4, 75);
    assert_eq!(b.deadline(audio, 1, 100, 1000, 0), DONE);
    let traps = b.gate.traps.get();
    let wrong: &[(u64, u16, &[u64])] = &[
        (0, ASK, &[1, 0, 100, 1000, 0]),
        (any | 1 << 24, ASK, &[1, 0, 100, 1000, 0]),
        (audio, 0, &[]),
        (audio, 5, &[1]),
        (audio, ASK, &[2, 0, 100, 1000]),
        (audio, ASK, &[2, 0, 100, 1000, 0, 0]),
        // The number is taken.
        (audio, ASK, &[1, 0, 100, 1000, 0]),
        // No such class, and classes it has no right to.
        (audio, ASK, &[2, 3, 100, 1000, 0]),
        (audio, ASK, &[2, 1, 100, 100, 0]),
        (audio, ASK, &[2, 2, 100, 100, 0]),
        // No such core, and none by the lower half of the word.
        (any, ASK, &[2, 0, 100, 1000, 2]),
        (any, ASK, &[2, 1, 100, 100, 2]),
        (any, ASK, &[2, 0, 100, 1000, 1 << 32]),
        // Out of bounds.
        (any, ASK, &[2, 0, 0, 1000, 0]),
        (any, ASK, &[2, 0, 9, 1000, 0]),
        (any, ASK, &[2, 0, 1001, 1000, 0]),
        (any, ASK, &[2, 0, 100, 10_001, 0]),
        (any, ASK, &[2, 0, u64::MAX, 0, 0]),
        (any, ASK, &[2, 1, 1001, 1001, 0]),
        (any, ASK, &[2, 1, 100, 200, 0]),
        (any, ASK, &[2, 2, 101, 101, 0]),
        (audio, CHANGE, &[1, 9, 1000]),
        (audio, CHANGE, &[1, 100, 10_001]),
        (audio, CHANGE, &[1, 100]),
        (audio, CHANGE, &[1, 200, 1000, 0]),
        // Another's.
        (any, CHANGE, &[1, 100, 1000]),
        (any, END, &[1]),
        (audio, END, &[2]),
        (audio, END, &[1, 0]),
        (audio, STATE, &[2]),
        (audio, STATE, &[3]),
        (audio, STATE, &[1 << 32]),
        (audio, STATE, &[]),
    ];
    for (badge, label, said) in wrong {
        assert_eq!(b.say(*badge, *label, said), (REFUSED, vec![]), "{said:?}");
    }
    assert_eq!(b.gate.traps.get(), traps);
    assert_eq!(b.parts(audio, 0), [10, 64]);
}

#[test]
fn there_is_an_end_to_a_core_an_asker_and_the_rows() {
    let mut b = Bench::new(4, 5);
    let (one, two) = (asker(1, 3, 40), asker(2, 9, 75));
    // The asker's own part, which is of each core.
    assert_eq!(b.deadline(one, 1, 410, 1000, 0), LIMIT);
    assert_eq!(b.deadline(one, 1, 400, 1000, 0), DONE);
    assert_eq!(b.deadline(one, 2, 10, 1000, 0), LIMIT);
    assert_eq!(b.deadline(one, 2, 10, 1000, 1), DONE);
    // The core's: 74 of the first, 50 of the second.
    assert_eq!(b.deadline(two, 1, 350, 1000, 0), LIMIT);
    assert_eq!(b.deadline(two, 1, 340, 1000, 0), DONE);
    assert_eq!(b.deadline(two, 2, 500, 1000, 1), LIMIT);
    assert_eq!(b.deadline(two, 2, 500, 1000, ANY), LIMIT);
    assert_eq!(b.say(two, CHANGE, &[1, 350, 1000]).0, LIMIT);
    // How many it has, of whatever class.
    assert_eq!(b.say(one, ASK, &[3, 1, 100, 100, ANY]).0, DONE);
    assert_eq!(b.say(one, ASK, &[4, 1, 100, 100, ANY]).0, LIMIT);
    // The rows.
    assert_eq!(b.say(two, ASK, &[5, 1, 100, 100, ANY]).0, DONE);
    assert_eq!(b.say(two, ASK, &[6, 2, 100, 100, ANY]).0, LIMIT);
    b.end(one, 3);
    assert_eq!(b.say(two, ASK, &[6, 2, 100, 100, ANY]).0, DONE);
}

#[test]
fn any_core_is_the_one_with_the_most_room() {
    let mut b = Bench::new(5, 12);
    let one = asker(1, 12, 75);
    let mut cores = Vec::new();
    for name in 0..5 {
        let (label, words) = b.say(one, ASK, &[name, 0, 200, 1000, ANY]);
        assert_eq!(label, DONE);
        cores.push(words[0]);
    }
    // 74 and 50 are free: then 54, 34, and the two in turn.
    assert_eq!(cores, [0, 0, 1, 0, 1]);
    // Of the others, the core with the fewest of the class.
    let mut cores = Vec::new();
    for (name, class) in [(10, 1), (11, 1), (12, 2), (13, 1)] {
        cores.push(b.say(one, ASK, &[name, class, 100, 100, ANY]).1[0]);
    }
    assert_eq!(cores, [0, 1, 0, 0]);
}

#[test]
fn a_long_revoke_is_ended_in_steps() {
    let mut b = Bench::new(6, 2);
    let one = asker(1, 2, 75);
    assert_eq!(b.deadline(one, 1, 500, 1000, 0), DONE);
    let from = place(CLIENTS, b.next);
    for n in 0..500 {
        let to = place(CLIENTS, 6000 + n);
        b.gate.hang(to, b.contexts[0], 0, false, Some(from));
    }
    assert_eq!(b.say(one, END, &[1]), (DONE, vec![1]));
    // Its time is gone at once, and it is still in the books.
    assert_eq!(b.time(b.contexts[0]).budget, 0);
    assert!(b.copies(0) > 300);
    assert_eq!(b.say(one, CHANGE, &[1, 400, 1000]).0, REFUSED);
    b.now.set(b.now.get() + 5000);
    assert_eq!(b.parts(one, 0), [50, 24]);
    b.end(one, 1);
    assert_eq!(b.parts(one, 0), [50, 24]);
    b.now.set(b.now.get() + 1000);
    assert_eq!(b.parts(one, 0), [0, 74]);
}

/// The kernel says that it took it from a thread more often than it
/// can be with one: it is not nobody's before the kernel says so.
#[test]
fn a_context_is_free_only_when_the_kernel_says_so() {
    let mut b = Bench::new(8, 2);
    let one = asker(1, 2, 75);
    assert_eq!(b.deadline(one, 1, 500, 1000, 0), DONE);
    let context = b.contexts[0];
    b.gate
        .objects
        .borrow_mut()
        .get_mut(&context)
        .unwrap()
        .time
        .bound = 6;
    assert_eq!(b.say(one, END, &[1]), (DONE, vec![1]));
    assert_eq!(b.say(one, END, &[1]), (DONE, vec![0]));

    // One that never comes back: no call goes on for ever, each says
    // that something is left, and what it had is never free.
    assert_eq!(b.deadline(one, 2, 200, 1000, 0), DONE);
    let context = b.contexts[1];
    b.gate
        .objects
        .borrow_mut()
        .get_mut(&context)
        .unwrap()
        .time
        .bound = u32::MAX;
    b.now.set(b.now.get() + 1000);
    for _ in 0..100 {
        assert_eq!(b.say(one, END, &[2]), (DONE, vec![1]));
        b.now.set(b.now.get() + 1000);
    }
    assert_eq!(b.parts(one, 0), [20, 54]);
    assert_eq!(b.deadline(one, 2, 200, 1000, 0), REFUSED);
}

/// Each method the scheduler calls fails once, for good or for now.
#[test]
fn whatever_fails_the_time_can_be_ended() {
    for status in [Status::NoRights, Status::Busy, Status::Preempted] {
        let mut failed = 0;
        for after in 0..12 {
            let mut b = Bench::new(7, 2);
            let one = asker(1, 2, 75);
            b.gate.fails.set(Some((after, status)));
            let mut worst = DONE;
            for (label, said) in [
                (ASK, &[1, 0, 200, 1000, 0][..]),
                (CHANGE, &[1, 300, 1000]),
                (END, &[1]),
            ] {
                let (answer, words) = b.say(one, label, said);
                if answer == FAILED {
                    assert_ne!(words[0], 0);
                    assert_ne!(status, Status::Busy);
                }
                worst = worst.max(answer);
                b.now.set(b.now.get() + 1);
            }
            failed += u32::from(worst == FAILED);
            b.gate.fails.set(None);
            if b.scheduler.find(one, 1).is_some() {
                assert!(b.parts(one, 0)[0] >= 20);
                b.end(one, 1);
            }
            b.now.set(b.now.get() + 1000);
            assert_eq!(b.say(one, STATE, &[0]), (DONE, vec![0, 74, 0, 2, 3]));
        }
        let hard = status == Status::NoRights;
        // Told what it has, told other words, told none, the revoke
        // and the unbind.
        assert_eq!(failed, if hard { 5 } else { 0 });
    }
}

#[test]
fn random_calls_and_the_books_are_right() {
    let (mut done, mut limited, mut failed, mut changed) = (0, 0, 0, 0);
    for seed in 1..=60u64 {
        let mut b = Bench::new(seed * 7919, 9);
        let askers = [asker(1, 5, 45), asker(2, 4, 70), asker(3, 9, 30)];
        for _ in 0..600 {
            let g = b.gate;
            b.now
                .set(b.now.get() + [0, 1, 40, 900][g.random(4) as usize]);
            if g.random(40) == 0 {
                let status = [Status::NoRights, Status::Busy][g.random(2) as usize];
                g.fails.set(Some((g.random(4) as u32, status)));
            }
            if g.random(20) == 0 {
                g.slow.set((0, g.random(9) as u32));
            }
            let badge = askers[g.random(3) as usize];
            let name = g.random(4);
            let period = 100 + g.random(1900);
            let budget = 10 + g.random(period / 2);
            let class = g.random(3).saturating_sub(1);
            let label = [ASK, ASK, CHANGE, END, STATE][g.random(5) as usize];
            let budget = if class == 1 { period } else { budget };
            let core = [0, 1, ANY][g.random(3) as usize];
            let (answer, _) = match label {
                ASK => b.say(badge, ASK, &[name, class, budget, period, core]),
                CHANGE => b.say(badge, CHANGE, &[name, budget, period]),
                END => b.say(badge, END, &[name]),
                _ => b.say(badge, STATE, &[core & 1]),
            };
            done += u32::from(answer == DONE);
            limited += u32::from(answer == LIMIT);
            failed += u32::from(answer == FAILED);
            changed += u32::from((answer, label) == (DONE, CHANGE));
            // Its holder binds it to threads, as it likes.
            let n = g.random(9) as usize;
            if b.copies(n) != 0 {
                let context = b.contexts[n];
                let mut objects = g.objects.borrow_mut();
                objects.get_mut(&context).unwrap().time.bound = g.random(4) as u32;
            }
        }
        b.gate.fails.set(None);
        for badge in askers {
            for name in 0..4 {
                if b.scheduler.find(badge, name).is_some() {
                    b.end(badge, name);
                }
            }
        }
        b.now.set(b.now.get() + 2000);
        for (core, room) in ROOM.iter().enumerate() {
            let state = b.say(askers[0], STATE, &[core as u64]);
            assert_eq!(state, (DONE, vec![0, u64::from(*room), 0, 9, 3]));
        }
    }
    // It did come to all of it.
    std::println!("{done} done, {limited} limited, {failed} failed, {changed} changed");
    assert!(done > 5000 && limited > 1000 && failed > 100 && changed > 300);
}
