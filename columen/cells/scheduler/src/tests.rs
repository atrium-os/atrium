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
use columen_rt::buffer::Buffer;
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
    front: (100, 1000),
    late: 5,
    split: 50,
    look: 20_000,
    between: 1_600,
    keep: 320_000,
};
/// Two cores: a little of the first is out, and a quarter of the
/// second. There is a third, which does not run.
const SPOKEN: [u32; 3] = [1, 25, 100];
const ROOM: [u32; 2] = [74, 50];

/// Words a context had, from when, and until when if it has them no
/// more.
#[derive(Clone, Copy, Debug)]
struct Had {
    context: Id,
    badge: u64,
    time: Time,
    until: Option<u64>,
    /// Whether anybody was given it: if the kernel did not take all of
    /// its words, nobody is, and no thread runs on it.
    out: bool,
}

struct Bench {
    gate: &'static Small,
    now: &'static Cell<u64>,
    scheduler: Scheduler<'static, Small>,
    contexts: Vec<Id>,
    /// Whose each context is, if it is a deadline or a reserve.
    whose: BTreeMap<Id, u64>,
    had: Vec<Had>,
    next: u32,
    front: [u32; 3],
    /// When a small budget was above the shared level last: the core,
    /// the context and until when that counts.
    ups: Vec<(u32, Id, u64)>,
}

fn leak<T>(t: T) -> &'static mut T {
    Box::leak(Box::new(t))
}

fn asker(number: u64, most: u8, parts: u8) -> u64 {
    Asker::new(number, &Class::ALL, most, parts).badge()
}

impl Bench {
    fn new(seed: u64, rows: usize) -> Bench {
        Bench::with_front(seed, rows, [0; 3])
    }

    fn with_front(seed: u64, rows: usize, front: [u32; 3]) -> Bench {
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
            front: leak(front),
            bounds: BOUNDS,
            now: leak(|| now.get()),
        };
        Bench {
            gate,
            now,
            scheduler: Scheduler::over(
                Kernel::new(gate).with(Buffer::over(&gate.words)),
                own,
                leak(vec![Row::EMPTY; rows]),
                leak(vec![Share::EMPTY; rows]),
            ),
            contexts,
            whose: BTreeMap::new(),
            had: Vec::new(),
            next: THEIRS,
            front,
            ups: Vec::new(),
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
        // A look that is due would be taken with the call.
        self.scheduler.watch();
        let before: Vec<Time> = self.contexts.iter().map(|c| self.time(*c)).collect();
        self.gate.told.borrow_mut().clear();
        let answer = self.scheduler.handle(&Request {
            badge,
            label,
            count: said.len(),
            words,
        });
        if label == ASK && answer.label != REFUSED && answer.label != LIMIT {
            // Which contexts it became shows in what changed: two for
            // one in front, and neither is a deadline's then.
            for (new, before) in self.contexts.iter().zip(&before) {
                if self.time(*new) == *before {
                    continue;
                }
                self.whose.remove(new);
                if [Class::Deadline.raw(), Class::Reserve.raw()].contains(&said[1]) {
                    self.whose.insert(*new, badge);
                }
            }
        }
        for (context, before) in self.contexts.iter().zip(before) {
            let after = self.time(*context);
            // One that has a time and is given another is told so in two
            // calls. After each it has no more than before, or than in
            // the end.
            if label == CHANGE && before.budget != 0 {
                for (_, now, _) in self.gate.told.borrow().iter().filter(|t| t.0 == *context) {
                    let within = |of: Time| {
                        (now.budget, now.period) == (of.budget, of.period) && now.level <= of.level
                    };
                    assert!(
                        within(before) || within(after),
                        "{before:?} {now:?} {after:?}"
                    );
                }
            }
            assert_eq!(after.level, after.most);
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
                    out: false,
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
        let given = (0..self.contexts.len()).map(|n| (self.contexts[n], self.copies(n) != 0));
        let given: BTreeMap<Id, bool> = given.collect();
        for had in self.had.iter_mut().filter(|h| h.until.is_none()) {
            had.out |= given[&had.context];
        }
        self.look();
        (answer.label, answer.words().to_vec())
    }

    /// The parts of a core that are out, and were within the last
    /// period of what had them: of one asker, or of all. A context
    /// that had several within it has the most of them.
    fn out(&self, core: u32, badge: Option<u64>) -> u32 {
        let now = self.now.get();
        let counts = |h: &&Had| {
            h.time.core == core
                && badge.is_none_or(|b| b == h.badge)
                && h.until.is_none_or(|until| until + h.time.period > now)
        };
        let of = |h: &Had| (h.time.budget * 100).div_ceil(h.time.period) as u32;
        let mut most = BTreeMap::new();
        for had in self.had.iter().filter(counts) {
            let parts = most.entry((had.context, had.badge)).or_insert(0);
            *parts = of(had).max(*parts);
        }
        most.values().sum()
    }

    fn look(&mut self) {
        let now = self.now.get();
        let past = |h: &Had| h.until.is_some_and(|until| until + h.time.period <= now);
        self.had.retain(|h| !past(h));
        for core in 0..2u32 {
            let front = self.front[core as usize];
            assert!(self.out(core, None) <= ROOM[core as usize] - front);
            let (all, _) = self.scheduler.taken(core, 0, None, now);
            assert!(self.out(core, None) <= all, "the books say less");
            for badge in self.whose.values() {
                let most = match badge {
                    0 => 100,
                    badge => Asker::from_badge(*badge).unwrap().parts,
                };
                assert!(self.out(core, Some(*badge)) <= u32::from(most));
            }
        }
        for core in 0..2u32 {
            self.promises(core);
        }
        self.fronts();
        self.slices();
        // What is nobody's has no time, no thread and no copy. What
        // is given and can go on is at the level the books say.
        for (n, row) in self.scheduler.rows.iter().enumerate() {
            if row.stage == Stage::Live {
                assert_eq!(self.time(self.contexts[n]).level, row.load.level);
            }
            if matches!(row.stage, Stage::Free | Stage::Resting) {
                let time = self.time(self.contexts[n]);
                assert_eq!((time.budget, time.bound), (0, 0));
                assert_eq!(self.copies(n), 0);
            }
        }
    }

    /// Every deadline of the core is kept, beside all that the kernel
    /// was told of the others within their last periods.
    fn promises(&self, core: u32) {
        let load = |h: &Had| Load {
            budget: h.time.budget,
            period: h.time.period,
            level: h.time.level,
        };
        // A reserve is below them all, and nothing is said of when.
        let of = |h: &&Had| h.out && h.time.core == core && h.time.level >= levels::DEADLINE;
        let mut heavy: BTreeMap<Id, Load> = BTreeMap::new();
        for had in self.had.iter().filter(of) {
            let all = heavy.entry(had.context).or_insert(load(had));
            *all = all.or(load(had));
        }
        for had in self.had.iter().filter(of) {
            let row = self.contexts.iter().position(|c| *c == had.context);
            let live = self.scheduler.rows[row.unwrap()].stage == Stage::Live;
            if had.until.is_some() || !live {
                continue;
            }
            let others = heavy.iter().filter(|(id, _)| **id != had.context);
            let others = others.map(|(_, load)| *load);
            let kept = is_kept(load(had), others, BOUNDS.late, &mut 1_000_000);
            assert!(kept, "{:?} beside {heavy:?}", load(had));
        }
    }

    /// The levels, the links and the fronts of each core.
    fn fronts(&mut self) {
        // It asks whether two are a pair, and must not part them by it.
        assert_eq!(self.gate.parted.get(), 0);
        let now = self.now.get();
        self.ups.retain(|(_, _, until)| *until > now);
        for (n, row) in self.scheduler.rows.iter().enumerate() {
            let (id, time) = (self.contexts[n], self.time(self.contexts[n]));
            let above = (levels::SHARED + 1..levels::SERVERS).contains(&time.level);
            let of = row.other.filter(|_| row.stage == Stage::Second);
            if self.scheduler.rows[of.unwrap_or(n)].stage == Stage::Live {
                // For whom a thread works on it.
                let numbers = self.gate.numbers.borrow();
                assert_eq!(numbers.get(&id), Some(&(row.badge >> 20)));
            }
            // One that was told its words and not its level goes to
            // nobody.
            let out = self.copies(n) != 0 || self.gate.pairs.borrow().values().any(|z| *z == id);
            if above && time.budget != 0 && out {
                assert_eq!((time.budget, time.period), BOUNDS.front);
                // Another's only while the kernel has not taken its level.
                let front = &self.scheduler.front;
                assert_eq!(row.class, Class::Front);
                assert!(row.badge == front.up || (front.unsure && front.from.is_none()));
                assert!(self.front[time.core as usize] >= 10);
                self.ups.retain(|(_, had, _)| *had != id);
                self.ups.push((time.core, id, now + time.period));
            }
            match (row.stage, row.other) {
                (Stage::Live, Some(other)) => {
                    assert_eq!(
                        self.gate.pairs.borrow().get(&id),
                        Some(&self.contexts[other])
                    );
                    assert_eq!(self.scheduler.rows[other].stage, Stage::Second);
                }
                // Nobody has a way to it.
                (Stage::Second, Some(_)) => assert_eq!(self.copies(n), 0),
                (Stage::Free | Stage::Resting | Stage::Live, _) => {
                    let links = self.gate.pairs.borrow();
                    assert!(links.iter().all(|(a, z)| *a != id && *z != id));
                }
                _ => {}
            }
        }
        for core in 0..3 {
            let up = self.ups.iter().filter(|(on, ..)| *on == core).count();
            assert!(up <= 1, "two in front of core {core} in one period");
        }
    }

    /// The table of the askers says how many times each has on a core,
    /// and every slice is one of what was asked for.
    fn slices(&self) {
        let mut times: BTreeMap<(u64, u32), u32> = BTreeMap::new();
        for (n, row) in self.scheduler.rows.iter().enumerate() {
            let named = !matches!(row.stage, Stage::Free | Stage::Resting | Stage::Second);
            if named && matches!(row.class, Class::Shared | Class::Front) {
                *times.entry((row.badge, row.core)).or_insert(0) += 1;
            }
            // Only a time that is as it was given is told slices, and of a
            // pair only the second.
            let whole = match row.stage {
                Stage::Live => row.class == Class::Shared,
                Stage::Second => {
                    let first = self.scheduler.rows[row.other.unwrap()];
                    assert_eq!(first.class, Class::Front);
                    first.stage == Stage::Live
                }
                _ => false,
            };
            assert_eq!(row.asked != 0, whole, "{row:?}");
            if whole {
                let time = self.time(self.contexts[n]);
                assert_eq!(
                    (time.budget, time.period),
                    (row.load.budget, row.load.budget)
                );
                assert!(time.budget <= row.asked && time.budget >= row.asked.min(BOUNDS.split));
            }
        }
        for row in self
            .scheduler
            .rows
            .iter()
            .filter(|r| r.stage != Stage::Free)
        {
            let of = (row.badge, row.core);
            let has = times.get(&of).copied().unwrap_or(0);
            assert_eq!(self.scheduler.shares.times(of.0, of.1), has, "{row:?}");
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

    /// End all of one asker's. What is left never grows.
    fn leave(&mut self, badge: u64) {
        let mut last = u64::MAX;
        for _ in 0..1000 {
            match self.say(0, LEAVE, &[badge]) {
                (DONE, left) => {
                    assert!(left[0] <= last, "{left:?} after {last}");
                    last = left[0];
                    if last == 0 {
                        return;
                    }
                }
                (FAILED, _) => {}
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
    assert_eq!(audio.badge(), 7 << 20 | 3 << 12 | 40 << 5 | 1);
    assert_eq!(Asker::from_badge(audio.badge()), Some(audio));
    assert!(audio.may(Class::Deadline) && !audio.may(Class::Shared));
    assert!(!audio.may(Class::Background));
    let shell = Asker::chooser(7);
    assert_eq!(shell.badge(), 7 << 20 | 16);
    assert_eq!(Asker::from_badge(shell.badge()), Some(shell));
    // Nobody's number, more parts than a core has, and one who chooses
    // and has something else by it.
    let rights = 3 << 12 | 40 << 5 | 1;
    for wrong in [
        rights,
        7 << 20 | 101 << 5,
        7 << 20 | 16 | 2,
        7 << 20 | 16 | 1 << 12,
        7 << 20 | 16 | 1 << 5,
    ] {
        assert_eq!(Asker::from_badge(wrong), None);
    }
    for class in Class::ALL {
        assert_eq!(Class::from_raw(class.raw()), Some(class));
    }
    assert_eq!(Class::from_raw(5), None);
    assert_eq!(Asker::from_badge(Asker::WHOLE.badge()), None);
}

/// The one place where a manifest becomes rights.
#[test]
fn a_manifest_gives_what_it_says_and_no_more() {
    let last = (1u64 << 44) - 1;
    for number in [1, 1 << 32, last] {
        for (window, deadlines) in [(false, 0), (true, 0), (false, 30), (true, 100)] {
            let manifest = Manifest {
                window,
                deadlines,
                most: 255,
            };
            let badge = Asker::of_cell(number, manifest).badge();
            let one = Asker::from_badge(badge).unwrap();
            assert_eq!((one.number, one.most, one.parts), (number, 255, deadlines));
            assert!(one.may(Class::Shared) && one.may(Class::Background));
            assert_eq!(one.may(Class::Front), window);
            assert_eq!(one.may(Class::Deadline), deadlines != 0);
            // It says of nobody that they are in front, itself included.
            let mut b = Bench::with_front(41, 4, ASIDE);
            for name in [0, badge] {
                assert_eq!(b.say(badge, FRONT, &[name]).0, REFUSED);
            }
            // And only one with a window is taken for one who can be.
            let named = b.say(shell(), FRONT, &[badge]).0;
            assert_eq!(named, if window { DONE } else { REFUSED });
        }
        // Who chooses gets no time of any class.
        let chooser = Asker::chooser(number).badge();
        let mut b = Bench::with_front(42, 4, ASIDE);
        for class in 0..5 {
            assert_eq!(b.say(chooser, ASK, &[1, class, 100, 1000, 0]).0, REFUSED);
        }
        assert_eq!(b.say(chooser, FRONT, &[0]).0, DONE);
    }
    // A number there is no room for is nobody's and not another's.
    let too_large = Asker::of_cell(last + 1, Manifest::default());
    assert_eq!(Asker::from_badge(too_large.badge()), None);
    assert_eq!(Asker::from_badge(Asker::chooser(u64::MAX).badge()), None);
}

/// No number comes twice, and there is an end.
#[test]
fn a_number_is_given_once() {
    let mut numbers = Numbers::after(0);
    assert_eq!([numbers.give(), numbers.give()], [Some(1), Some(2)]);
    let mut numbers = Numbers::after(LAST_NUMBER - 1);
    assert_eq!(numbers.give(), Some((1 << 44) - 1));
    for _ in 0..3 {
        assert_eq!(numbers.give(), None);
    }
}

#[test]
fn the_bounds_follow_the_counter() {
    let b = Bounds::of(3_000_000_000);
    assert_eq!(
        (b.least, b.deadline, b.late),
        (1_140_000, 300_000_000, 570_000)
    );
    assert_eq!((b.shared, b.background), (12_000_000, 6_000_000));
    assert!(b.least <= b.split && b.split < b.shared && b.between < b.look);
    // Whatever rate a counter has, there are times that fit.
    for rate in [1000, 1_000_000, u64::MAX] {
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
    assert_eq!(asked, (DONE, vec![1, 1]));
    let first = b.contexts[0];
    // 10,000 is 13 doublings and a quarter of one, 995 is 9 and three.
    let level = levels::DEADLINE + (13 * 4 - 9 * 4) - 3;
    let time = |budget, period, level| Time {
        budget,
        period,
        core: 1,
        level,
        most: level,
        bound: 0,
    };
    assert_eq!(b.time(first), time(200, 995, level));
    assert_eq!(b.say(audio, STATE, &[1]), (DONE, vec![21, 29, 1, 3, 3, 0]));
    assert_eq!(b.say(audio, STATE, &[0]), (DONE, vec![0, 74, 1, 3, 3, 0]));

    // More counts at once, and less when the old period has gone by.
    assert_eq!(b.say(audio, CHANGE, &[5, 400, 1000]), (DONE, vec![1]));
    assert_eq!(b.time(first), time(400, 995, level));
    assert_eq!(b.parts(audio, 1), [41, 9]);
    assert_eq!(b.say(audio, CHANGE, &[5, 100, 500]), (DONE, vec![1]));
    assert_eq!(b.time(first), time(100, 495, level + 4));
    assert_eq!(b.parts(audio, 1), [41, 9]);
    // Two changes, and the longest period of the three.
    b.now.set(b.now.get() + 10);
    assert_eq!(b.say(audio, CHANGE, &[5, 250, 1000]), (DONE, vec![1]));
    b.now.set(b.now.get() + 984);
    assert_eq!(b.parts(audio, 1), [41, 9]);
    b.now.set(b.now.get() + 1);
    assert_eq!(b.parts(audio, 1), [26, 24]);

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
    assert_eq!(b.say(audio, STATE, &[1]), (DONE, vec![26, 24, 1, 3, 3, 0]));
    assert_eq!(b.deadline(audio, 5, 200, 1000, 1), DONE);
    assert_eq!(b.deadline(audio, 6, 10, 1000, 0), LIMIT);
    b.now.set(b.now.get() + 1000);
    assert_eq!(b.say(audio, STATE, &[1]), (DONE, vec![21, 29, 1, 3, 3, 0]));
}

/// With the kernel's rule for other words: a period that runs goes on
/// to its end, and gives no more than any budget it had meanwhile.
#[test]
fn nobody_gets_more_by_asking_again_and_again() {
    #[derive(Clone, Copy, Default)]
    struct Runs {
        most: u64,
        used: u64,
        until: u64,
    }
    let mut b = Bench::new(2, 8);
    let audio = asker(1, 8, 30);
    let mut runs = [Runs::default(); 8];
    let (mut whole, mut changes) = (0, 0);
    let begun = b.now.get();
    for n in 0..8000u64 {
        b.now.set(b.now.get() + 10);
        // A quarter of a short period, and of one four times as long.
        let words = [(125, 505), (500, 2005)][(n / 3 % 2) as usize];
        b.deadline(audio, 1, words.0, words.1, 0);
        changes += u32::from(b.say(audio, CHANGE, &[1, words.0, words.1]).0 == DONE);
        if n % 997 == 0 && b.scheduler.find(audio, 1).is_some() {
            b.end(audio, 1);
        }
        // Whoever has it always has work.
        for (runs, context) in runs.iter_mut().zip(&b.contexts) {
            let time = b.time(*context);
            if time.budget == 0 {
                *runs = Runs::default();
                continue;
            }
            if runs.until <= b.now.get() {
                *runs = Runs {
                    most: time.budget,
                    used: 0,
                    until: b.now.get() + time.period,
                };
            }
            runs.most = runs.most.min(time.budget);
            let more = runs.most.saturating_sub(runs.used);
            runs.used += more;
            whole += more;
        }
    }
    let gone = b.now.get() - begun;
    assert!(changes > 5000, "{changes}");
    assert!(whole >= gone / 5, "{whole} of {gone}: nothing was tried");
    assert!(whole <= gone * 30 / 100 + 600, "{whole} of {gone}");
}

/// What is given is kept, and what was given before still is.
#[test]
fn a_deadline_that_would_break_a_promise_is_not_given() {
    let mut b = Bench::new(9, 40);
    let one = asker(1, 40, 75);
    // Two of the same kind. A third is done in time itself, after 115
    // and twice 2 * 90 + 5, and the two would not be: 95, 185 and 225.
    assert_eq!(b.deadline(one, 1, 90, 505, 0), DONE);
    assert_eq!(b.deadline(one, 2, 90, 505, 0), DONE);
    assert_eq!(b.deadline(one, 3, 110, 505, 0), LIMIT);
    assert_eq!(b.deadline(one, 3, 108, 505, 0), LIMIT);
    assert_eq!(b.parts(one, 0)[1], 38);
    // Neither may one that is there grow into it.
    assert_eq!(b.deadline(one, 4, 100, 5005, 0), DONE);
    assert_eq!(b.say(one, CHANGE, &[4, 108, 505]).0, LIMIT);
    assert_eq!(b.say(one, CHANGE, &[4, 90, 5005]).0, DONE);
    b.end(one, 4);
    b.now.set(b.now.get() + 5000);
    // On any core it goes to the one with less room, where it is kept.
    assert_eq!(b.deadline(one, 5, 1250, 5005, 1), DONE);
    let (label, words) = b.say(one, ASK, &[3, 0, 110, 505, ANY]);
    assert_eq!((label, words), (DONE, vec![1, 1]));
    // To the count.
    assert_eq!(b.deadline(one, 6, 107, 505, 0), DONE);
}

/// What is changed and ended at once was heavy a moment ago, and its
/// last words do not say so.
#[test]
fn what_rests_is_as_heavy_as_it_was() {
    let mut b = Bench::new(12, 8);
    let one = asker(1, 8, 75);
    assert_eq!(b.deadline(one, 1, 100, 505, 0), DONE);
    assert_eq!(b.deadline(one, 2, 100, 505, 0), DONE);
    assert_eq!(b.say(one, CHANGE, &[1, 10, 5005]).0, DONE);
    b.end(one, 1);
    // 105 and twice 205 are more than 500. The parts are there.
    assert_eq!(b.parts(one, 0)[1], 34);
    assert_eq!(b.deadline(one, 3, 100, 505, 0), LIMIT);
    b.now.set(b.now.get() + 5000);
    assert_eq!(b.deadline(one, 3, 100, 505, 0), DONE);
}

/// As many as there can be on a core, each of them tiny.
#[test]
fn there_is_an_end_to_the_deadlines_of_a_core() {
    let mut b = Bench::new(10, 40);
    let one = asker(1, 40, 75);
    for name in 0..16 {
        assert_eq!(b.deadline(one, name, 10, 10_000 - name * 100, 0), DONE);
    }
    assert_eq!(b.deadline(one, 20, 10, 10_000, 0), LIMIT);
    assert_eq!(b.say(one, CHANGE, &[3, 11, 10_000]).0, DONE);
    b.end(one, 3);
    assert_eq!(b.deadline(one, 20, 10, 10_000, 0), LIMIT);
    b.now.set(b.now.get() + 10_000);
    assert_eq!(b.deadline(one, 20, 10, 10_000, 0), DONE);
}

#[test]
fn a_level_follows_from_the_class_and_the_period() {
    let bounds = Bounds::of(3_000_000_000);
    let micros = |n: u64| n * 3000;
    let level = |class, budget, period| {
        let load = bounds.load(class, (micros(budget), micros(period)));
        load.unwrap().level
    };
    assert_eq!(level(Class::Shared, 5000, 5000), levels::SHARED);
    assert_eq!(level(Class::Background, 2000, 2000), levels::BACKGROUND);
    let mut last = levels::DEADLINE;
    for period in (570..=100_000).rev() {
        let level = level(Class::Deadline, 380, period);
        assert!((last..=last + 1).contains(&level), "{period}: {level}");
        last = level;
    }
    assert!((40..=levels::HIGHEST).contains(&last));
    const {
        assert!(levels::BACKGROUND < levels::SHARED && levels::SHARED < levels::SERVERS);
        assert!(levels::SERVERS < levels::ROOT && levels::ROOT < levels::DEADLINE);
    }
    // Its period is shorter than what was asked for by what a release
    // can be late.
    let load = bounds.load(Class::Deadline, (micros(380), micros(1000)));
    assert_eq!(load.unwrap().period, micros(810));
    assert_eq!(
        bounds.load(Class::Deadline, (micros(811), micros(1000))),
        None
    );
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
        (any | 127 << 5, ASK, &[1, 0, 100, 1000, 0]),
        (audio, 0, &[]),
        (audio, 7, &[1]),
        (audio, ASK, &[2, 0, 100, 1000]),
        (audio, ASK, &[2, 0, 100, 1000, 0, 0]),
        // The number is taken.
        (audio, ASK, &[1, 0, 100, 1000, 0]),
        // No such class, and classes it has no right to.
        (any, ASK, &[2, 4, 100, 100, 0]),
        (any, ASK, &[2, 5, 100, 100, 0]),
        (any, LEAVE, &[any]),
        (any, LEAVE, &[0]),
        (audio, LEAVE, &[audio]),
        // Without a badge there are reserves and nothing else, and only
        // an asker leaves.
        (0, ASK, &[1, 1, 100, 100, 0]),
        (0, ASK, &[1, 4, 9, 1000, 0]),
        (0, ASK, &[1, 4, 100, 10_001, 0]),
        (0, ASK, &[1, 4, 100, 1000, 2]),
        (0, FRONT, &[0]),
        (0, FRONT, &[any]),
        (0, LEAVE, &[5]),
        (0, LEAVE, &[]),
        (0, LEAVE, &[audio, 0]),
        (0, LEAVE, &[0, 9]),
        (0, LEAVE, &[3, 2]),
        (0, LEAVE, &[1, 9, 9]),
        (any, LEAVE, &[1, 9]),
        (audio, ASK, &[2, 3, 100, 100, 0]),
        // It does not say who is in front.
        (any, FRONT, &[any]),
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
    assert_eq!(b.parts(audio, 0), [11, 63]);
}

#[test]
fn there_is_an_end_to_a_core_an_asker_and_the_rows() {
    let mut b = Bench::new(4, 5);
    let (one, two) = (asker(1, 3, 40), asker(2, 9, 75));
    // The asker's own part, which is of each core.
    assert_eq!(b.deadline(one, 1, 410, 1005, 0), LIMIT);
    assert_eq!(b.deadline(one, 1, 400, 1005, 0), DONE);
    assert_eq!(b.deadline(one, 2, 10, 1005, 0), LIMIT);
    assert_eq!(b.deadline(one, 2, 10, 1005, 1), DONE);
    // The core's: 74 of the first, 50 of the second.
    assert_eq!(b.deadline(two, 1, 1750, 5005, 0), LIMIT);
    assert_eq!(b.deadline(two, 1, 1700, 5005, 0), DONE);
    assert_eq!(b.deadline(two, 2, 2500, 5005, 1), LIMIT);
    assert_eq!(b.deadline(two, 2, 2500, 5005, ANY), LIMIT);
    assert_eq!(b.say(two, CHANGE, &[1, 1750, 5005]).0, LIMIT);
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
        let (label, words) = b.say(one, ASK, &[name, 0, 100, 1000, ANY]);
        assert_eq!(label, DONE);
        cores.push(words[0]);
    }
    // 74 and 50 are free, and each has 11.
    assert_eq!(cores, [0, 0, 0, 1, 0]);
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
    assert_eq!(b.deadline(one, 1, 500, 1005, 0), DONE);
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

/// What a server goes on with is for whoever calls without a badge,
/// counts as a deadline does, and comes at the servers' level.
#[test]
fn a_reserve_is_taken_from_what_deadlines_can_have() {
    let mut b = Bench::new(50, 8);
    let one = asker(1, 8, 75);
    assert_eq!(b.say(0, ASK, &[1, 4, 200, 1000, 0]), (DONE, vec![0, 0]));
    let time = Time {
        budget: 200,
        period: 1000,
        core: 0,
        level: levels::SERVERS,
        most: levels::SERVERS,
        bound: 0,
    };
    assert_eq!(b.time(b.contexts[0]), time);
    assert_eq!(b.parts(one, 0), [0, 54]);
    assert_eq!(b.parts(0, 0), [20, 54]);
    // Nobody ends it who comes with a badge, and it is not changed.
    assert_eq!(b.say(one, END, &[1]).0, REFUSED);
    assert_eq!(b.say(0, CHANGE, &[1, 100, 1000]).0, REFUSED);
    // The most room, and an end to it on every core.
    assert_eq!(b.say(0, ASK, &[2, 4, 100, 1000, ANY]).1, [0, 0]);
    assert_eq!(b.say(0, ASK, &[3, 4, 400, 1000, ANY]).1, [1, 0]);
    assert_eq!(b.say(0, ASK, &[4, 4, 450, 1000, ANY]).0, LIMIT);
    assert_eq!(b.say(0, ASK, &[4, 4, 450, 1000, 0]).0, LIMIT);
    assert_eq!(b.say(0, ASK, &[4, 4, 440, 1000, 0]).0, DONE);
    assert_eq!(b.deadline(one, 1, 10, 1000, 0), LIMIT);
    // What it had is free when its period is over.
    b.end(0, 4);
    assert_eq!(b.parts(one, 0), [0, 0]);
    b.now.set(b.now.get() + 1000);
    assert_eq!(b.parts(one, 0), [0, 44]);
    // All of them go at once, and nobody else's.
    assert_eq!(b.deadline(one, 1, 100, 1000, 0), DONE);
    b.leave(0);
    b.now.set(b.now.get() + 1000);
    assert_eq!(b.parts(0, 0), [0, 63]);
    assert_eq!(b.parts(0, 1), [0, 50]);
}

/// Whoever is gone leaves nothing, whatever it had and called it.
#[test]
fn all_times_of_one_asker_end_and_no_others() {
    for status in [None, Some(Status::NoRights), Some(Status::Busy)] {
        for after in 0..12 {
            let mut b = Bench::with_front(51, 12, ASIDE);
            let (one, two) = (asker(1, 9, 30), asker(2, 9, 30));
            for badge in [one, two] {
                let front = u64::from(badge == two);
                assert_eq!(b.deadline(badge, u64::MAX, 100, 1000, 0), DONE);
                assert_eq!(b.say(badge, ASK, &[7, 1, 400, 400, 0]).0, DONE);
                assert_eq!(b.say(badge, ASK, &[1 << 40, 2, 100, 100, 1]).0, DONE);
                assert_eq!(b.say(badge, ASK, &[0, 3, 400, 400, front]).0, DONE);
            }
            assert_eq!(b.say(0, ASK, &[7, 4, 100, 1000, 1]).0, DONE);
            // One that takes more than a step.
            let context = b.contexts[0];
            let bound = |time: &mut Time| time.bound = 6;
            bound(&mut b.gate.objects.borrow_mut().get_mut(&context).unwrap().time);
            b.gate.fails.set(status.map(|status| (after, status)));
            b.leave(one);
            b.gate.fails.set(None);
            assert_eq!(b.say(0, LEAVE, &[one]), (DONE, vec![0]));
            b.now.set(b.now.get() + 1000);
            assert_eq!(b.say(one, STATE, &[0]).1[2], 0);
            assert_eq!(b.say(two, STATE, &[0]).1[2], 5);
            assert_eq!(b.say(0, STATE, &[0]).1[2..4], [1, 6]);
        }
    }
}

/// The order that whoever starts cells keeps (supervisor's note §7)
/// carries it all: `LEAVE` keeps no list of those that are gone, so one
/// whose way is still somewhere has times again.
#[test]
fn whoever_has_the_way_still_asks_again() {
    let mut b = Bench::new(53, 6);
    let one = asker(1, 3, 75);
    assert_eq!(b.deadline(one, 1, 100, 1000, 0), DONE);
    b.leave(one);
    assert_eq!(b.deadline(one, 1, 100, 1000, 0), DONE);
    b.leave(one);
    b.now.set(b.now.get() + 1000);
    assert_eq!(b.say(one, STATE, &[0]).1[2], 0);
}

#[test]
fn all_askers_in_a_range_leave() {
    let mut b = Bench::new(54, 12);
    let askers = [3, 4, 5, 9].map(|n| asker(n, 3, 20));
    for badge in askers {
        assert_eq!(b.deadline(badge, 1, 100, 1000, 0), DONE);
        assert_eq!(b.say(badge, ASK, &[2, 1, 400, 400, 1]).0, DONE);
    }
    assert_eq!(b.say(0, ASK, &[1, 4, 50, 1000, 1]).0, DONE);
    for left in [5, 4, 3, 2, 1, 0, 0] {
        assert_eq!(b.say(0, LEAVE, &[4, 9]), (DONE, vec![left]));
    }
    b.now.set(b.now.get() + 1000);
    for (badge, has) in askers.into_iter().zip([2, 0, 0, 0]) {
        assert_eq!(b.say(badge, STATE, &[0]).1[2], has);
    }
    assert_eq!(b.say(0, STATE, &[0]).1[2], 1);
}

/// A time that never comes back does not keep the others out.
#[test]
fn one_that_does_not_end_keeps_no_other_of_the_asker() {
    let mut b = Bench::new(52, 4);
    let one = asker(1, 4, 75);
    for name in 0..3 {
        assert_eq!(b.deadline(one, name, 100, 1000, 0), DONE);
    }
    let context = b.contexts[0];
    let bound = |time: &mut Time| time.bound = u32::MAX;
    bound(&mut b.gate.objects.borrow_mut().get_mut(&context).unwrap().time);
    for left in [3, 2, 1, 1] {
        assert_eq!(b.say(0, LEAVE, &[one]), (DONE, vec![left]));
    }
    b.now.set(b.now.get() + 1000);
    assert_eq!(b.say(one, STATE, &[0]).1[2], 1);
}

/// The kernel says that it took it from a thread more often than it
/// can be with one: it is not nobody's before the kernel says so.
#[test]
fn a_context_is_free_only_when_the_kernel_says_so() {
    let mut b = Bench::new(8, 2);
    let one = asker(1, 2, 75);
    assert_eq!(b.deadline(one, 1, 300, 1000, 0), DONE);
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
    assert_eq!(b.parts(one, 0), [21, 53]);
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
            assert_eq!(b.say(one, STATE, &[0]), (DONE, vec![0, 74, 0, 2, 3, 0]));
        }
        let hard = status == Status::NoRights;
        // Told whose it is, what it has and its level, told others, told
        // none, the revoke and the unbind.
        assert_eq!(failed, if hard { 8 } else { 0 });
    }
}

#[test]
fn random_calls_and_the_books_are_right() {
    let (mut done, mut limited, mut failed, mut changed) = (0, 0, 0, 0);
    for seed in 1..=3000u64 {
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
            let mut badge = askers[g.random(3) as usize];
            let name = g.random(4);
            let period = 100 + g.random(1900);
            let budget = 10 + g.random(period / 2);
            let class = g.random(3).saturating_sub(1);
            let mut label = [ASK, ASK, CHANGE, END, STATE][g.random(5) as usize];
            let mut class = class;
            if g.random(8) == 0 {
                (badge, class) = (0, 4);
            }
            if g.random(60) == 0 {
                label = LEAVE;
            }
            let budget = if class == 1 { period } else { budget };
            let core = [0, 1, ANY][g.random(3) as usize];
            let (answer, _) = match label {
                LEAVE => b.say(0, LEAVE, &[badge]),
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
        b.leave(0);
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
            let untold = b.scheduler.untold;
            assert_eq!(state, (DONE, vec![0, u64::from(*room), 0, 9, 3, untold]));
        }
    }
    // It did come to all of it.
    std::println!("{done} done, {limited} limited, {failed} failed, {changed} changed");
    assert!(done > 5000 && limited > 1000 && failed > 100 && changed > 300);
}

/// A core's level for each of the asker's times in front.
fn level_of(b: &Bench, badge: u64, name: u64) -> u8 {
    let n = b.scheduler.find(badge, name).unwrap();
    b.time(b.contexts[n]).level
}

const ASIDE: [u32; 3] = [10, 10, 10];

fn shell() -> u64 {
    Asker::chooser(99).badge()
}

#[test]
fn a_time_in_front_is_a_small_one_and_a_shared_one() {
    let mut b = Bench::with_front(20, 8, ASIDE);
    let one = asker(1, 8, 75);
    assert_eq!(b.say(one, ASK, &[1, 3, 400, 400, 1]), (DONE, vec![1, 0]));
    let [first, second] = [b.contexts[0], b.contexts[1]];
    let time = |budget, period| Time {
        budget,
        period,
        core: 1,
        level: levels::SHARED,
        most: levels::SHARED,
        bound: 0,
    };
    assert_eq!(b.time(first), time(100, 1000));
    assert_eq!(b.time(second), time(400, 400));
    assert_eq!(b.gate.pairs.borrow().get(&first), Some(&second));
    // Its asker has the first alone.
    assert_eq!((b.copies(0), b.copies(1)), (1, 0));
    // Two rows, and ten parts are set aside whoever is in front.
    assert_eq!(b.say(one, STATE, &[1]), (DONE, vec![0, 40, 2, 6, 3, 0]));
    // One on a core. On any: where it has none, and then nowhere.
    assert_eq!(b.say(one, ASK, &[2, 3, 400, 400, 1]).0, LIMIT);
    assert_eq!(b.say(one, ASK, &[2, 3, 400, 400, ANY]), (DONE, vec![0, 0]));
    assert_eq!(b.say(one, ASK, &[3, 3, 400, 400, ANY]).0, LIMIT);
    // Other words are for the second, and the two stay together.
    assert_eq!(b.say(one, CHANGE, &[1, 200, 200]), (DONE, vec![0]));
    assert_eq!(b.time(first), time(100, 1000));
    assert_eq!(b.time(second), time(200, 200));
    b.end(one, 1);
    // Not another whole budget at once.
    assert_eq!(b.say(one, ASK, &[1, 3, 400, 400, 1]).0, LIMIT);
    assert_eq!(b.say(one, STATE, &[1]).1[2..4], [3, 5]);
    b.now.set(b.now.get() + 1000);
    assert_eq!(b.say(one, ASK, &[1, 3, 400, 400, 1]).0, DONE);
}

#[test]
fn a_core_can_have_no_front() {
    let mut b = Bench::with_front(21, 8, [9, 10, 10]);
    let one = asker(1, 3, 75);
    assert_eq!(b.say(one, ASK, &[1, 3, 400, 400, 0]).0, REFUSED);
    // Of the one that does not run nothing is given either.
    assert_eq!(b.say(one, ASK, &[1, 3, 400, 400, 2]).0, REFUSED);
    assert_eq!(b.say(one, ASK, &[1, 3, 400, 400, ANY]), (DONE, vec![1, 0]));
    // It counts as two, and with one more shared the asker is full.
    let two = asker(2, 2, 75);
    assert_eq!(b.say(two, ASK, &[1, 1, 100, 100, ANY]), (DONE, vec![0, 0]));
    assert_eq!(b.say(two, ASK, &[2, 3, 100, 100, 1]).0, LIMIT);
    b.end(two, 1);
    assert_eq!(b.say(two, ASK, &[2, 3, 100, 100, 1]).0, DONE);
}

#[test]
fn the_front_goes_to_one_after_the_other() {
    let mut b = Bench::with_front(22, 12, ASIDE);
    let [one, two, three] = [1, 2, 3].map(|n| asker(n, 4, 75));
    for badge in [one, two, three] {
        for core in 0..2 {
            let asked = b.say(badge, ASK, &[core, 3, 400, 400, core]);
            assert_eq!(asked, (DONE, vec![core, 0]));
        }
    }
    let up = |b: &Bench| {
        [one, two, three].map(|badge| {
            let levels = [0, 1].map(|name| level_of(b, badge, name));
            assert_eq!(levels[0], levels[1]);
            levels[0] == levels::FRONT
        })
    };
    assert_eq!(up(&b), [false; 3]);
    // The first at once, on both cores.
    assert_eq!(b.say(shell(), FRONT, &[one]), (DONE, vec![1]));
    assert_eq!(up(&b), [true, false, false]);
    assert_eq!(b.scheduler.until(), FOREVER);
    // The next a period later, and of two the last, at the same moment.
    let begun = b.now.get();
    assert_eq!(b.say(shell(), FRONT, &[two]), (DONE, vec![0]));
    assert_eq!(up(&b), [false; 3]);
    assert_eq!(b.scheduler.until(), begun + 1000);
    b.now.set(begun + 600);
    assert_eq!(b.say(shell(), FRONT, &[three]), (DONE, vec![0]));
    assert_eq!(b.scheduler.until(), begun + 1000);
    b.now.set(begun + 999);
    b.scheduler.turn();
    assert_eq!(up(&b), [false; 3]);
    // Without anybody asking.
    b.now.set(begun + 1000);
    b.scheduler.turn();
    b.look();
    assert_eq!(up(&b), [false, false, true]);
    assert_eq!(b.scheduler.until(), FOREVER);
    // Or with whatever is asked first.
    assert_eq!(b.say(shell(), FRONT, &[one]), (DONE, vec![0]));
    b.now.set(b.now.get() + 1000);
    b.say(two, STATE, &[0]);
    assert_eq!(up(&b), [true, false, false]);
    // To say it again is nothing, and nobody can be in front.
    assert_eq!(b.say(shell(), FRONT, &[one]), (DONE, vec![1]));
    assert_eq!(b.say(shell(), FRONT, &[0]).0, DONE);
    assert_eq!(up(&b), [false; 3]);
    // What is asked for in front is up from the start.
    b.end(two, 1);
    b.now.set(b.now.get() + 1000);
    assert_eq!(b.say(shell(), FRONT, &[two]), (DONE, vec![1]));
    assert_eq!(b.say(two, ASK, &[1, 3, 400, 400, 1]).0, DONE);
    assert_eq!(up(&b), [false, true, false]);
}

#[test]
fn only_who_may_says_who_is_in_front() {
    let mut b = Bench::with_front(23, 8, ASIDE);
    let one = asker(1, 8, 75);
    let audio = Asker::new(2, &[Class::Deadline], 4, 75).badge();
    for (badge, said) in [
        (one, &[one][..]),
        (audio, &[one]),
        (shell(), &[audio]),
        (shell(), &[1]),
        (shell(), &[]),
        (shell(), &[one, 0]),
    ] {
        assert_eq!(b.say(badge, FRONT, said), (REFUSED, vec![]));
        assert_eq!(b.scheduler.front.wish, 0);
    }
}

/// A level that is not told stays owed, and nobody is up before all
/// others are down.
#[test]
fn a_level_that_fails_is_told_later() {
    let mut b = Bench::with_front(24, 12, ASIDE);
    let [one, two] = [1, 2].map(|n| asker(n, 4, 75));
    for badge in [one, two] {
        for core in 0..2 {
            assert_eq!(b.say(badge, ASK, &[core, 3, 400, 400, core]).0, DONE);
        }
    }
    b.gate.fails.set(Some((1, Status::NoRights)));
    assert_eq!(b.say(shell(), FRONT, &[one]), (DONE, vec![0]));
    let now = b.now.get();
    assert_eq!(b.scheduler.until(), now + 1000);
    assert_eq!(level_of(&b, one, 1), levels::SHARED);
    assert_eq!(b.say(shell(), FRONT, &[one]), (DONE, vec![1]));
    assert_eq!(level_of(&b, one, 1), levels::FRONT);
    // One that stays up: the period begins when it is down.
    b.gate.fails.set(Some((0, Status::NoRights)));
    assert_eq!(b.say(shell(), FRONT, &[two]), (DONE, vec![0]));
    assert_eq!(level_of(&b, one, 0), levels::FRONT);
    b.now.set(now + 5000);
    b.scheduler.turn();
    assert_eq!(level_of(&b, one, 0), levels::SHARED);
    assert_eq!(level_of(&b, two, 0), levels::SHARED);
    assert_eq!(b.scheduler.until(), now + 6000);
    b.now.set(now + 6000);
    b.scheduler.turn();
    assert_eq!(level_of(&b, two, 0), levels::FRONT);
}

/// Each step on the way in and out of a time in front fails once.
#[test]
fn whatever_fails_a_time_in_front_can_be_ended() {
    let mut failed = 0;
    for after in 0..20 {
        let mut b = Bench::with_front(25, 2, ASIDE);
        let one = asker(1, 2, 75);
        b.say(shell(), FRONT, &[one]);
        b.gate.fails.set(Some((after, Status::NoRights)));
        let mut worst = DONE;
        for (label, said) in [
            (ASK, &[1, 3, 400, 400, 0][..]),
            (CHANGE, &[1, 300, 300]),
            (END, &[1]),
        ] {
            worst = worst.max(b.say(one, label, said).0);
        }
        failed += u32::from(worst == FAILED);
        b.gate.fails.set(None);
        if b.scheduler.find(one, 1).is_some() {
            assert_eq!(b.say(one, CHANGE, &[1, 200, 200]).0, REFUSED);
            b.end(one, 1);
        }
        b.now.set(b.now.get() + 1000);
        assert_eq!(b.say(one, STATE, &[0]), (DONE, vec![0, 64, 0, 2, 3, 0]));
        assert_eq!(b.say(one, ASK, &[1, 3, 400, 400, 0]).0, DONE);
    }
    // Two times whose it is, words and level, the pair; words, level and whether it
    // is one; nought twice, and twice the revoke and the unbind.
    assert_eq!(failed, 16);
}

#[test]
fn random_fronts_and_the_books_are_right() {
    let (mut done, mut fronts, mut ups, mut failed, mut looks) = (0, 0, 0, 0, 0);
    let mut untold_in_all = 0;
    for seed in 1..=3000u64 {
        let mut b = Bench::with_front(seed * 6151, 12, ASIDE);
        let askers = [asker(1, 5, 45), asker(2, 4, 64), asker(3, 9, 30)];
        for _ in 0..600 {
            let g = b.gate;
            b.now
                .set(b.now.get() + [0, 1, 40, 900][g.random(4) as usize]);
            if g.random(40) == 0 {
                g.fails.set(Some((g.random(6) as u32, Status::NoRights)));
            }
            if g.random(20) == 0 {
                g.slow.set((0, g.random(9) as u32));
            }
            let badge = askers[g.random(3) as usize];
            let name = g.random(4);
            let class = [0, 1, 3, 3][g.random(4) as usize];
            let period = 100 + g.random(900);
            let budget = if class == 0 {
                10 + g.random(40)
            } else {
                period
            };
            let core = [0, 1, ANY][g.random(3) as usize];
            let (answer, _) = match g.random(7) {
                0..=1 => b.say(badge, ASK, &[name, class, budget, period, core]),
                2 => b.say(badge, CHANGE, &[name, budget, period]),
                3 => b.say(badge, END, &[name]),
                4 => b.say(badge, STATE, &[core & 1]),
                5 => {
                    fronts += 1;
                    b.say(shell(), FRONT, &[[0, badge, badge, badge][name as usize]])
                }
                _ => {
                    b.now.set(b.now.get() + g.random(2) * g.random(30_000));
                    for context in &b.contexts {
                        *g.ran.borrow_mut().entry(*context).or_insert(0) += g.random(5000);
                    }
                    b.scheduler.turn();
                    b.scheduler.watch();
                    looks += u32::from(b.scheduler.watch.next > b.now.get());
                    b.look();
                    (DONE, Vec::new())
                }
            };
            done += u32::from(answer == DONE);
            failed += u32::from(answer == FAILED);
            ups += b.ups.len();
            let n = g.random(12) as usize;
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
            let untold = b.scheduler.untold;
            let free = u64::from(*room) - 10;
            assert_eq!(state, (DONE, vec![0, free, 0, 12, 3, untold]));
            untold_in_all += untold;
        }
        assert!(b.gate.pairs.borrow().is_empty());
    }
    std::println!("{done} done, {fronts} fronts, {ups} up, {failed} failed, {looks} looks");
    assert!(done > 5000 && fronts > 3000 && ups > 3000 && failed > 100 && looks > 300);
    assert!(untold_in_all > 10, "{untold_in_all}");
}

/// More cores than levels that are told in one go.
#[test]
fn a_change_of_front_on_many_cores_is_made_in_steps() {
    const CORES: u32 = 20;
    let mut b = Bench::with_front(26, 80, ASIDE);
    b.scheduler.own.spoken = leak([0; CORES as usize]);
    b.scheduler.own.front = leak([10; CORES as usize]);
    let [one, two] = [1, 2].map(|n| asker(n, 40, 75));
    let ask = |b: &mut Bench, badge, core: u32| {
        let core = u64::from(core);
        let words = [core, Class::Front.raw(), 400, 400, core, 0];
        let answer = b.scheduler.handle(&Request {
            badge,
            label: ASK,
            count: 5,
            words,
        });
        assert_eq!(answer.label, DONE);
    };
    for core in 0..CORES {
        ask(&mut b, one, core);
        ask(&mut b, two, core);
    }
    let up = |b: &Bench, badge| {
        let up = |core: &u32| level_of(b, badge, u64::from(*core)) == levels::FRONT;
        (0..CORES).filter(up).count()
    };
    let say = |b: &mut Bench, badge| {
        let words = [badge, 0, 0, 0, 0, 0];
        let answer = b.scheduler.handle(&Request {
            badge: shell(),
            label: FRONT,
            count: 1,
            words,
        });
        assert_eq!(answer.label, DONE);
        answer.words()[0]
    };
    assert_eq!((say(&mut b, one), up(&b, one)), (0, 16));
    b.scheduler.turn();
    assert_eq!(up(&b, one), 20);
    // The period begins when the last of them is down.
    let begun = b.now.get();
    assert_eq!((say(&mut b, two), up(&b, one)), (0, 4));
    b.now.set(begun + 1000);
    b.scheduler.turn();
    assert_eq!((up(&b, one), up(&b, two)), (0, 0));
    assert_eq!(b.scheduler.until(), begun + 2000);
    b.now.set(begun + 2000);
    b.scheduler.turn();
    assert_eq!(up(&b, two), 16);
    b.scheduler.turn();
    assert_eq!(up(&b, two), 20);
    assert_eq!(b.scheduler.until(), FOREVER);
}

/// Whoever has the first can unbind it, and is without the second then
/// until it asks for other words. A second that nobody had for a while is
/// still its own.
#[test]
fn a_pair_that_its_holder_ended_is_made_again() {
    let mut b = Bench::with_front(27, 4, ASIDE);
    let one = asker(1, 4, 75);
    assert_eq!(b.say(one, ASK, &[1, 3, 400, 400, 0]).0, DONE);
    let [first, second] = [b.contexts[0], b.contexts[1]];
    b.gate.pairs.borrow_mut().remove(&first);
    assert_eq!(b.say(one, CHANGE, &[1, 300, 300]).0, DONE);
    assert_eq!(b.gate.pairs.borrow().get(&first), Some(&second));
    assert_eq!(b.say(one, CHANGE, &[1, 200, 200]).0, DONE);
    b.gate.pairs.borrow_mut().remove(&first);
    b.end(one, 1);
    assert_eq!(b.time(second).budget, 0);
}

/// What the holder of the first did with it is in the way of a pair:
/// that is no pair, and it is said.
#[test]
fn a_pair_that_cannot_be_made_is_not_taken_for_one() {
    let mut b = Bench::with_front(28, 4, ASIDE);
    let one = asker(1, 4, 75);
    assert_eq!(b.say(one, ASK, &[1, 3, 400, 400, 0]).0, DONE);
    let first = b.contexts[0];
    b.gate.pairs.borrow_mut().remove(&first);
    let mut thread = object(ObjectType::Thread, 0, 0, None);
    thread.thread.reserve = Some(first);
    b.gate.fresh(thread);
    assert_eq!(b.say(one, CHANGE, &[1, 300, 300]).0, FAILED);
    assert_eq!(b.say(one, CHANGE, &[1, 200, 200]).0, REFUSED);
    b.end(one, 1);
}

/// What is set aside is for the one in front: how many could be is
/// nothing to the deadlines, and it is not used up by them.
#[test]
fn many_that_could_be_in_front_take_nothing_more() {
    let mut b = Bench::with_front(29, 24, ASIDE);
    for n in 1..=10 {
        let badge = asker(n, 2, 75);
        assert_eq!(b.say(badge, ASK, &[1, 3, 400, 400, 0]).0, DONE);
        assert_eq!(b.parts(badge, 0), [0, 64]);
    }
    let one = asker(1, 2, 75);
    assert_eq!(b.say(shell(), FRONT, &[one]), (DONE, vec![1]));
    assert_eq!(b.parts(one, 0), [0, 64]);
    assert_eq!(level_of(&b, one, 1), levels::FRONT);
}

/// The old and the new words both count until the kernel has been told
/// the last of the two calls, and from then on for a period more: here
/// the clock goes on with every call. If the last fails they count until
/// the time is ended.
#[test]
fn both_words_count_until_the_last_call_is_through() {
    // To a shorter period, which is a higher level, and to a longer.
    for (from, to) in [(9000, 900), (900, 9000)] {
        for fails in [false, true] {
            let mut b = Bench::new(31, 2);
            let one = asker(1, 2, 75);
            assert_eq!(b.deadline(one, 1, from / 10, from, 0), DONE);
            // As the kernel has it, which is a little shorter.
            let had = b.time(b.contexts[0]).period;
            let (gate, now) = (b.gate, b.now);
            let clock = |calls: u32| now.get() + u64::from(calls) * 50;
            b.scheduler.own.now = leak(move || clock(gate.traps.get()));
            if fails {
                gate.fails.set(Some((1, Status::NoRights)));
            }
            let (answer, _) = b.say(one, CHANGE, &[1, to / 10, to]);
            assert_eq!(answer, if fails { FAILED } else { DONE });
            let told = gate.told.borrow();
            let at = clock(told.last().unwrap().2);
            assert_eq!(told.len(), if fails { 1 } else { 2 });
            let row = b.scheduler.rows[0];
            let until = if fails { u64::MAX } else { at + had };
            assert!(row.until >= until, "{} {until}", row.until);
            assert_eq!(row.old_load.period, had);
            assert!(had > from - 10 && row.load.period > to - 10);
            assert!(row.load.period <= to);
        }
    }
}

/// Threads that always have work, one on each of these times: they take
/// turns on their cores, each for the slice the kernel was told, and the
/// scheduler looks when it is time.
struct Turns {
    queues: BTreeMap<u32, std::collections::VecDeque<(u64, u64)>>,
    /// How far each core is.
    at: BTreeMap<u32, u64>,
    ran: BTreeMap<(u64, u32), u64>,
}

impl Turns {
    fn of(b: &Bench, times: &[(u64, u64)]) -> Turns {
        let mut turns = Turns {
            queues: BTreeMap::new(),
            at: BTreeMap::new(),
            ran: BTreeMap::new(),
        };
        for (badge, name) in times {
            let n = b.scheduler.find(*badge, *name).unwrap();
            let core = b.scheduler.rows[n].core;
            turns
                .queues
                .entry(core)
                .or_default()
                .push_back((*badge, *name));
            turns.at.insert(core, b.now.get());
        }
        turns
    }

    /// Go on until then; what each asker ran on each core, in parts of
    /// 100 of the core.
    fn go(&mut self, b: &mut Bench, counts: u64) -> BTreeMap<(u64, u32), u64> {
        self.ran.clear();
        let end = b.now.get() + counts;
        while b.now.get() < end {
            let to = b.now.get() + 500;
            for (core, queue) in &mut self.queues {
                let at = self.at.get_mut(core).unwrap();
                while *at < to {
                    let (badge, name) = queue.pop_front().unwrap();
                    let n = b.scheduler.find(badge, name).unwrap();
                    let context = b.contexts[b.scheduler.rows[n].other.unwrap_or(n)];
                    let slice = b.time(context).budget;
                    *at += slice;
                    *b.gate.ran.borrow_mut().entry(context).or_insert(0) += slice;
                    *self.ran.entry((badge, *core)).or_insert(0) += slice;
                    queue.push_back((badge, name));
                }
            }
            b.now.set(to);
            if b.scheduler.until() <= to {
                b.scheduler.turn();
                b.scheduler.watch();
                b.look();
            }
        }
        self.ran
            .iter()
            .map(|(who, ran)| (*who, ran * 100 / counts))
            .collect()
    }
}

#[test]
fn an_app_has_one_share_of_each_core() {
    let mut b = Bench::with_front(5, 20, ASIDE);
    let [one, many] = [asker(1, 9, 0), asker(2, 12, 0)];
    let mut times = Vec::new();
    let mut ask = |b: &mut Bench, badge, name, class: Class, core| {
        let said = [name, class.raw(), 1000, 1000, core];
        assert_eq!(b.say(badge, ASK, &said).0, DONE);
        times.push((badge, name));
    };
    // The first core: one beside four, of which one can be in front.
    ask(&mut b, one, 1, Class::Shared, 0);
    ask(&mut b, many, 1, Class::Front, 0);
    for name in 2..5 {
        ask(&mut b, many, name, Class::Shared, 0);
    }
    // The second: one beside one.
    ask(&mut b, one, 2, Class::Shared, 1);
    ask(&mut b, many, 5, Class::Shared, 1);
    let mut turns = Turns::of(&b, &times);
    let _ = turns.go(&mut b, 3 * BOUNDS.look);
    let had = turns.go(&mut b, 20 * BOUNDS.look);
    for (who, parts) in &had {
        assert!((47..=52).contains(parts), "{who:?} {parts} of {had:?}");
    }
    let slices = |b: &Bench, badge, name| {
        let n = b.scheduler.find(badge, name).unwrap();
        let row = b.scheduler.rows[n];
        b.time(b.contexts[row.other.unwrap_or(n)]).budget
    };
    assert_eq!(slices(&b, many, 2), 250);
    assert_eq!((slices(&b, one, 1), slices(&b, many, 5)), (1000, 1000));

    // Another slice, and another time: each is a part from the start.
    assert_eq!(b.say(many, CHANGE, &[3, 600, 600]).0, DONE);
    assert_eq!(slices(&b, many, 3), 150);
    assert_eq!(b.say(many, ASK, &[9, 1, 1000, 1000, 0]).0, DONE);
    assert_eq!(slices(&b, many, 9), 250);

    // All ended and asked for again: still a part.
    for name in [1, 2, 3, 4, 9] {
        b.end(many, name);
    }
    assert_eq!(b.say(many, ASK, &[1, 1, 1000, 1000, 0]).0, DONE);
    assert_eq!(slices(&b, many, 1), 250);
    // With only one of its threads it comes back to the whole.
    let mut turns = Turns::of(&b, &[(one, 1), (many, 1)]);
    let _ = turns.go(&mut b, 14 * BOUNDS.look);
    let had = turns.go(&mut b, 10 * BOUNDS.look);
    assert!(had.values().all(|p| (47..=52).contains(p)), "{had:?}");
    assert!(slices(&b, many, 1) > 880);
}

#[test]
fn what_ends_is_not_given_a_slice() {
    let mut b = Bench::with_front(7, 12, ASIDE);
    let [one, many] = [asker(1, 9, 0), asker(2, 12, 0)];
    assert_eq!(b.say(one, ASK, &[1, 1, 1000, 1000, 0]).0, DONE);
    for (name, class) in [(1, Class::Front), (2, Class::Shared), (3, Class::Shared)] {
        assert_eq!(
            b.say(many, ASK, &[name, class.raw(), 1000, 1000, 0]).0,
            DONE
        );
    }
    let first = b.scheduler.find(many, 1).unwrap();
    let second = b.scheduler.rows[first].other.unwrap();
    // The revoke of one of the two comes to no end.
    b.gate.slow.set((0, 1000));
    assert_eq!(b.say(many, END, &[1]), (DONE, vec![1]));
    let mut turns = Turns::of(&b, &[(one, 1), (many, 2), (many, 3)]);
    let _ = turns.go(&mut b, 5 * BOUNDS.look);
    for n in [first, second] {
        assert_eq!(b.time(b.contexts[n]).budget, 0);
    }
    b.gate.slow.set((0, 0));
    b.end(many, 1);
}

#[test]
fn a_look_is_in_steps_and_not_beside_a_change_of_front() {
    let mut b = Bench::with_front(9, 60, ASIDE);
    let [one, many] = [asker(1, 9, 0), asker(2, 60, 0)];
    assert_eq!(b.say(one, ASK, &[1, 3, 1000, 1000, 0]).0, DONE);
    let mut times = vec![(one, 1)];
    for name in 1..=40 {
        assert_eq!(b.say(many, ASK, &[name, 1, 1000, 1000, 0]).0, DONE);
        times.push((many, name));
    }
    let mut turns = Turns::of(&b, &times);
    let _ = turns.go(&mut b, BOUNDS.look - 1000);
    let mut steps = 0;
    while b.scheduler.watch.step.is_some() || steps == 0 {
        b.now.set(b.scheduler.next_look());
        let before = b.gate.made.get();
        b.scheduler.watch();
        let calls = b.gate.made.get() - before;
        assert!(calls != 0 && calls <= LOOK_CALLS, "{calls}");
        let next = b.gate.made.get();
        b.scheduler.watch();
        assert_eq!(b.gate.made.get(), next, "two steps in one period");
        steps += 1;
        assert!(steps < 10);
    }
    assert!(steps >= 3, "{steps}");
    let n = b.scheduler.find(many, 40).unwrap();
    // Some had one turn more than others in so short a time.
    assert!(b.time(b.contexts[n]).budget <= BOUNDS.split * 5 / 4);

    // While somebody comes to the front there is no look, and then one.
    b.now.set(b.scheduler.next_look());
    b.scheduler.front.wish = one;
    let before = b.gate.made.get();
    b.scheduler.watch();
    assert_eq!(b.gate.made.get(), before);
    b.scheduler.turn();
    b.now.set(b.scheduler.until());
    b.scheduler.turn();
    let before = b.gate.made.get();
    b.scheduler.watch();
    assert!(b.gate.made.get() > before);
}

#[test]
fn who_asks_without_a_pause_does_not_hold_up_a_look() {
    let mut b = Bench::new(11, 12);
    let [one, many] = [asker(1, 9, 0), asker(2, 12, 0)];
    assert_eq!(b.say(one, ASK, &[1, 1, 1000, 1000, 0]).0, DONE);
    for name in 1..=4 {
        assert_eq!(b.say(many, ASK, &[name, 1, 1000, 1000, 0]).0, DONE);
    }
    // Requests alone, and never a moment without one.
    for _ in 0..100 {
        b.now.set(b.now.get() + BOUNDS.look / 10);
        for context in b.contexts.iter().take(5) {
            *b.gate.ran.borrow_mut().entry(*context).or_insert(0) += 5000;
        }
        let _ = b.scheduler.handle(&Request {
            badge: one,
            label: STATE,
            count: 1,
            words: [0; WORDS],
        });
    }
    let n = b.scheduler.find(many, 1).unwrap();
    assert_eq!(b.time(b.contexts[n]).budget, 250);
}

#[test]
fn a_look_that_fails_breaks_nothing() {
    let mut untold = 0;
    for (at, status) in (0..12).flat_map(|at| [(at, Status::NoRights), (at, Status::Busy)]) {
        let mut b = Bench::new(13, 12);
        let [one, many] = [asker(1, 9, 0), asker(2, 12, 0)];
        assert_eq!(b.say(one, ASK, &[1, 1, 1000, 1000, 0]).0, DONE);
        let mut times = vec![(one, 1)];
        for name in 1..=4 {
            assert_eq!(b.say(many, ASK, &[name, 1, 1000, 1000, 0]).0, DONE);
            times.push((many, name));
        }
        let mut turns = Turns::of(&b, &times);
        b.gate.fails.set(Some((at, status)));
        let _ = turns.go(&mut b, 2 * BOUNDS.look);
        b.gate.fails.set(None);
        untold += b.scheduler.untold;
        let had = turns.go(&mut b, 20 * BOUNDS.look);
        assert!(
            had.values().all(|p| (46..=53).contains(p)),
            "{at} {status:?} {had:?}"
        );
        for (badge, name) in times {
            let n = b.scheduler.find(badge, name).unwrap();
            assert_eq!(b.scheduler.rows[n].stage, Stage::Live);
            assert!(!b.scheduler.rows[n].unsure);
        }
    }
    assert!(untold > 0);
}
