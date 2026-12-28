//! What is promised, against a core that is run count by count with
//! the kernel's rules.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
extern crate std;

use crate::promise::{is_kept, response, Load};
use std::vec::Vec;
use std::{assert, assert_eq};

/// Numbers that look random.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// A thread with its context, as the kernel has them.
#[derive(Clone, Copy)]
struct Runs {
    load: Load,
    left: u64,
    owes: u64,
    /// The end of the period that runs.
    until: Option<u64>,
    ready: bool,
    /// When it had its last turn: the longest ago is next.
    turn: u64,
}

impl Runs {
    fn new(load: Load) -> Runs {
        Runs {
            load,
            left: 0,
            owes: 0,
            until: None,
            ready: false,
            turn: 0,
        }
    }

    /// What was overrun comes off a new budget; more than half of it
    /// and the period goes by.
    fn begin(&mut self, now: u64) {
        let paid = self.owes.min(self.load.budget);
        self.owes -= paid;
        self.left = self.load.budget - paid;
        if paid > self.load.budget / 2 {
            self.left = 0;
        }
        self.until = Some(now + self.load.period);
    }

    /// Other words: a period that runs keeps its end, what was used of
    /// it is used, and it gives no more than it began with.
    fn tell(&mut self, load: Load) {
        let used = self.load.budget - self.left.min(self.load.budget);
        self.left = self.left.min(load.budget.saturating_sub(used));
        self.load = load;
    }

    /// The clock is at `now`: a period may be over.
    fn look(&mut self, now: u64) {
        if self.until.is_some_and(|until| until <= now) {
            self.until = None;
        }
        if self.until.is_none() && self.ready {
            self.begin(now);
        }
    }

    fn wants(&self) -> bool {
        self.ready && self.left != 0
    }
}

/// What the others do.
#[derive(Clone, Copy, PartialEq)]
enum How {
    /// Each begins a period, waits for as long as it can keep its
    /// budget, and from then on has always work. The one that is looked
    /// at becomes ready at that moment.
    Worst,
    /// They wake and sleep as the dice say, and so does it, never
    /// more often than once in its period.
    Random,
}

/// Run the first of `loads` beside the others on one core, and say how
/// long it took at most from being ready to having used its budget. All
/// below them always have work, and are in the kernel for up to
/// `late` when somebody becomes ready; whoever ends a budget stays for
/// up to `late`.
fn longest(loads: &[Load], late: u64, how: How, dice: &mut Dice) -> u64 {
    longest_with(loads, None, late, how, dice)
}

/// The same, with other words for all at some time.
fn longest_with(
    loads: &[Load],
    change: Option<(u64, &[Load])>,
    late: u64,
    how: How,
    dice: &mut Dice,
) -> u64 {
    let mut all: Vec<Runs> = loads.iter().map(|load| Runs::new(*load)).collect();
    let longest_period = loads.iter().map(|load| load.period).max().unwrap();
    let start = longest_period * 2;
    let end = start + loads[0].period * if how == How::Worst { 3 } else { 12 };
    let (mut work, mut since, mut worst) = (0, 0, 0);
    let mut next = start;
    // Who has the core without being the one to have it, and until when.
    let mut held: Option<(Option<usize>, u64)> = None;
    let mut last: Option<usize> = None;
    for now in 0..end {
        if let Some((_, news)) = change.filter(|(at, _)| *at == now) {
            for (runs, new) in all.iter_mut().zip(news) {
                runs.tell(*new);
            }
        }
        for (n, runs) in all.iter_mut().enumerate().skip(1) {
            let Load { budget, period, .. } = runs.load;
            runs.ready = match how {
                How::Worst => now + period - budget == start || now >= start,
                How::Random if dice.below(8) == 0 => dice.below(3) != 0,
                How::Random => runs.ready,
            };
            if !runs.ready && last == Some(n) {
                last = None;
            }
        }
        // The one that is looked at.
        if work == 0 && now >= next {
            (work, since) = (loads[0].budget, now);
            all[0].ready = true;
            next = now + loads[0].period;
            if how == How::Random {
                next += dice.below(3) * dice.below(loads[0].period);
            }
        }
        for runs in &mut all {
            runs.look(now);
        }
        if held.is_some_and(|(_, until)| until <= now) {
            held = None;
        }
        // In the worst case each only touches its budget before the start.
        let quiet = how == How::Worst && now < start;
        let best = (0..all.len())
            .filter(|n| all[*n].wants() && !quiet)
            // The one looked at has its turn last.
            .max_by_key(|n| {
                let one = &all[*n];
                let mine = last == Some(*n);
                (one.load.level, mine, u64::MAX - one.turn, *n)
            });
        if held.is_none() && last.is_none() && best.is_some() {
            // Whoever is below them is in the kernel.
            let long = if how == How::Worst {
                late
            } else {
                dice.below(late + 1)
            };
            if long != 0 {
                held = Some((None, now + long));
            }
        }
        let on = match held {
            Some((who, _)) => who,
            None => best,
        };
        if held.is_none() {
            last = best;
        } else if let Some((None, _)) = held {
            // They come after it.
            last = None;
            if held.is_some_and(|(_, until)| until == now + 1) {
                last = best;
            }
        }
        let Some(n) = on else { continue };
        all[n].turn = now + 1;
        if n == 0 {
            work -= 1;
            if work == 0 {
                worst = worst.max(now + 1 - since);
                all[0].ready = false;
                last = Some(usize::MAX);
            }
        }
        if all[n].left == 0 {
            all[n].owes += 1;
            continue;
        }
        all[n].left -= 1;
        // Nobody stays beyond the hold it is in.
        if all[n].left == 0 && n != 0 && held.is_none() {
            let long = if how == How::Worst {
                late
            } else {
                dice.below(late + 1)
            };
            if long != 0 {
                held = Some((Some(n), now + 1 + long));
            }
            last = Some(usize::MAX);
        }
    }
    // One that is not done is as late as it is by now.
    if work == 0 {
        worst
    } else {
        worst.max(end - since)
    }
}

fn load(budget: u64, period: u64, level: u8) -> Load {
    Load {
        budget,
        period,
        level,
    }
}

fn kept(loads: &[Load], late: u64) -> bool {
    is_kept(loads[0], loads[1..].iter().copied(), late, &mut 100_000)
}

#[test]
fn the_answer_worked_out_by_hand() {
    let one = load(10, 100, 5);
    let time = |others: &[Load], late| response(one, others.iter().copied(), late, &mut 1000);
    assert_eq!(time(&[], 0), Some(10));
    assert_eq!(time(&[], 3), Some(13));
    // Two budgets back to back: at the end of a period and the start of the next.
    assert_eq!(time(&[load(20, 50, 5)], 0), Some(50));
    assert_eq!(time(&[load(30, 50, 6)], 0), Some(70));
    // The third budget begins 50 + 5 after the start of the first.
    assert_eq!(time(&[load(45, 50, 6)], 0), None);
    assert_eq!(time(&[load(45, 50, 4)], 0), Some(10));
    // 10 + 20 + 20 is where the second period of the other ends; what it
    // is late by brings the next budget in.
    assert_eq!(time(&[load(20, 40, 5)], 0), Some(50));
    assert_eq!(time(&[load(20, 40, 5)], 6), Some(82));
    // No budget, one above its period, and no steps left.
    let steps = &mut 0;
    assert!(!is_kept(load(0, 100, 5), [].into_iter(), 0, &mut 9));
    assert!(!is_kept(load(101, 100, 5), [].into_iter(), 0, &mut 9));
    assert!(!is_kept(one, [load(1, 100, 5)].into_iter(), 0, steps));
    // Numbers that do not fit are no promise.
    let long = load(u64::MAX, u64::MAX, 5);
    assert!(!is_kept(long, [long].into_iter(), 1, &mut 1000));
    assert!(!is_kept(one, [load(5, 0, 5)].into_iter(), 1, &mut 1000));
}

/// All pairs and triples of small numbers.
#[test]
fn what_is_promised_in_the_small_is_kept() {
    let dice = &mut Dice(1);
    let (mut yes, mut no, mut tight) = (0, 0, 0);
    let mut try_it = |loads: &[Load], late| {
        if !kept(loads, late) {
            no += 1;
            return;
        }
        let took = longest(loads, late, How::Worst, dice);
        assert!(took <= loads[0].period, "{loads:?} {late}: {took}");
        let said = response(loads[0], loads[1..].iter().copied(), late, &mut 1000);
        assert!(took <= said.unwrap(), "{loads:?} {late}: {took} {said:?}");
        tight += u32::from(Some(took) == said);
        yes += 1;
    };
    for late in 0..3 {
        for t0 in 4..13 {
            for c0 in 1..t0 {
                for t1 in 2..9 {
                    for c1 in 1..=t1 {
                        for level in 1..4 {
                            let two = [load(c0, t0, 2), load(c1, t1, level)];
                            try_it(&two, late);
                            for (c2, t2) in [(1, 3), (1, 6), (2, 7)] {
                                try_it(&[two[0], two[1], load(c2, t2, 3)], late);
                            }
                        }
                    }
                }
            }
        }
    }
    std::println!("{yes} promised, {no} not, {tight} to the count");
    assert!(yes > 3000 && no > 3000 && tight > 500);
}

fn some(dice: &mut Dice, late: u64) -> Vec<Load> {
    let count = 2 + dice.below(4);
    (0..count)
        .map(|_| {
            let period = 20 + dice.below(180);
            let budget = (1 + dice.below(period / 3)).max(2 * late);
            load(budget, period, 1 + dice.below(4) as u8)
        })
        .collect()
}

#[test]
fn what_is_promised_at_random_is_kept() {
    let dice = &mut Dice(7);
    let mut yes = 0;
    for _ in 0..6000 {
        let late = dice.below(6);
        let loads = some(dice, late);
        if !kept(&loads, late) {
            continue;
        }
        yes += 1;
        for how in [How::Worst, How::Random, How::Random] {
            let took = longest(&loads, late, how, dice);
            assert!(took <= loads[0].period, "{loads:?} {late}: {took}");
        }
    }
    std::println!("{yes} promised");
    assert!(yes > 1000);
}

/// The others are given other words, once, at any time: a period that
/// runs goes on to its end with no more than either budget allows, and
/// the level is the new one at once. They count as the heavier of both.
#[test]
fn what_is_promised_is_kept_while_others_change() {
    let dice = &mut Dice(13);
    let (mut yes, mut alone) = (0, 0);
    for _ in 0..12_000 {
        let late = dice.below(4);
        let loads = some(dice, late);
        let mut news = some(dice, late);
        news.resize(loads.len(), load(0, 1, 0));
        let of = |n: usize| match news[n] {
            Load { budget: 0, .. } => loads[n],
            new => new,
        };
        let news: Vec<Load> = (0..loads.len())
            .map(|n| if n == 0 { loads[0] } else { of(n) })
            .collect();
        let heavy: Vec<Load> = loads.iter().zip(&news).map(|(a, b)| a.or(*b)).collect();
        if !kept(&heavy, late) {
            continue;
        }
        yes += 1;
        // Where it matters at all.
        alone += u32::from(heavy != loads && heavy != news);
        let span = loads.iter().map(|l| l.period).max().unwrap() * 2;
        for _ in 0..4 {
            let at = span + dice.below(loads[0].period * 3);
            for how in [How::Worst, How::Random] {
                let took = longest_with(&loads, Some((at, &news)), late, how, dice);
                assert!(
                    took <= loads[0].period,
                    "{loads:?} {news:?} {at} {late}: {took}"
                );
            }
        }
    }
    std::println!("{yes} promised, {alone} with other words");
    assert!(yes > 500 && alone > 200);
}

/// The simulation finds the two mistakes that are easy to make.
#[test]
fn a_promise_without_the_seam_or_the_lateness_is_not_kept() {
    let dice = &mut Dice(11);
    let (mut seam, mut lateness) = (0, 0);
    for _ in 0..3000 {
        let late = 1 + dice.below(5);
        let loads = some(dice, late);
        // As if every other began its period with the one looked at.
        let plain = |time: u64| {
            let above = loads[1..].iter().filter(|o| o.level >= loads[0].level);
            let sum: u64 = above
                .map(|o| time.div_ceil(o.period) * o.budget + late)
                .sum();
            loads[0].budget + late + sum
        };
        let mut time = plain(1);
        while time <= loads[0].period && plain(time) > time {
            time = plain(time);
        }
        let took = longest(&loads, late, How::Worst, dice);
        let broken = took > loads[0].period;
        seam += u32::from(broken && time <= loads[0].period);
        lateness += u32::from(broken && kept(&loads, 0));
    }
    std::println!("{seam} without the seam, {lateness} without the lateness");
    assert!(seam > 10 && lateness > 10);
}
