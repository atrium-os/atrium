//! The rule of shares by app against a core whose threads take turns,
//! with the loads of the note's table (§25).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
extern crate std;

use super::shares::*;
use std::collections::VecDeque;
use std::vec::Vec;
use std::{assert, assert_eq, vec};

const SHARE: u64 = 4_000;
const LEAST: u64 = 500;
const LOOK: u64 = 100_000;
const SPAN: u64 = 40_000_000;
const SWITCH: u64 = 25;

/// When a thread is ready, all in microseconds.
#[derive(Clone, Copy)]
enum When {
    Always,
    Never,
    /// Ready for the first, then asleep for the second, from the third on.
    Bursts(u64, u64, u64),
    /// Always, and its time is ended and asked for anew so often.
    Fresh(u64),
}

struct Thread {
    app: usize,
    when: When,
    slice: u64,
    turns: u64,
    made: u64,
    ran: u64,
}

/// The parts of 1000 of the core that each app had.
fn run(apps: &[Vec<When>]) -> Vec<u64> {
    let count = apps.iter().map(Vec::len).sum();
    let mut rows = vec![Share::EMPTY; count];
    let mut shares = Shares::over(&mut rows, 16 * LOOK);
    let badge = |app: usize| app as u64 + 1;
    let mut threads: Vec<Thread> = Vec::new();
    for (app, whens) in apps.iter().enumerate() {
        for when in whens {
            let number = shares.given(badge(app), 0).unwrap();
            threads.push(Thread {
                app,
                when: *when,
                slice: slice(SHARE, number, LEAST),
                turns: 0,
                made: 0,
                ran: 0,
            });
        }
    }
    let (mut now, mut look) = (0, LOOK);
    let mut queue: VecDeque<usize> = (0..count).collect();
    let mut asleep: Vec<(u64, usize)> = Vec::new();
    while now < SPAN {
        asleep.retain(|(until, n)| {
            if *until <= now {
                queue.push_back(*n);
            }
            *until > now
        });
        for t in &mut threads {
            if matches!(t.when, When::Fresh(life) if now >= t.made + life) {
                shares.gone(badge(t.app), 0, now);
                let number = shares.given(badge(t.app), 0).unwrap();
                (t.slice, t.turns, t.made) = (slice(SHARE, number, LEAST), 0, now);
            }
        }
        if now >= look {
            look = now + LOOK;
            shares.close(0, now);
            for t in &mut threads {
                t.turns = 0;
                t.slice = slice(SHARE, shares.number(badge(t.app), 0), LEAST);
            }
        }
        let Some(n) = queue.pop_front() else {
            now = asleep
                .iter()
                .map(|(until, _)| *until)
                .min()
                .unwrap_or(SPAN)
                .min(look);
            continue;
        };
        let t = &mut threads[n];
        let until = match t.when {
            When::Always | When::Fresh(_) => None,
            When::Never => Some(SPAN),
            When::Bursts(on, off, from) => {
                let at = (now + on + off - from % (on + off)) % (on + off);
                (at >= on).then(|| now + on + off - at)
            }
        };
        if let Some(until) = until {
            asleep.push((until, n));
            continue;
        }
        now += SWITCH + t.slice;
        t.ran += t.slice;
        let more = turns(t.slice, t.slice);
        t.turns += more;
        shares.had(badge(t.app), 0, more, t.turns);
        queue.push_back(n);
    }
    let of = |app| {
        threads
            .iter()
            .filter(|t| t.app == app)
            .map(|t| t.ran)
            .sum::<u64>()
    };
    (0..apps.len()).map(|app| of(app) * 1000 / SPAN).collect()
}

fn near(got: u64, wanted: u64) -> bool {
    got.abs_diff(wanted) <= 30
}

#[test]
fn an_app_has_one_share_with_any_number_of_threads() {
    use When::Always;
    for threads in 1..=8 {
        let had = run(&[vec![Always], vec![Always; threads]]);
        assert!(near(had[0], 490) && near(had[1], 490), "{threads} {had:?}");
    }
    let had = run(&[vec![Always], vec![Always; 2], vec![Always; 4]]);
    assert!(had.iter().all(|h| near(*h, 330)), "{had:?}");
}

#[test]
fn threads_that_sleep_cost_an_app_nothing() {
    use When::{Always, Bursts, Never};
    let mut with = vec![Always];
    with.extend([Never; 9]);
    let had = run(&[vec![Always], with]);
    assert!(near(had[0], 500) && near(had[1], 500), "{had:?}");
    // One hands over to the next.
    let one_of_8 = |n: u64| Bursts(30_000, 7 * 30_000, n * 30_000);
    let had = run(&[vec![Always], (0..8).map(one_of_8).collect()]);
    assert!(had[1] > 430 && had[1] < 520, "{had:?}");
}

#[test]
fn no_pattern_of_waking_gains_more_than_a_share() {
    use When::{Always, Bursts, Fresh};
    let others = |n: usize| vec![vec![Always]; n];
    let beside = |n: usize, app: Vec<When>| {
        let mut apps = others(n);
        apps.push(app);
        let had = run(&apps);
        let (last, rest) = had.split_last().unwrap();
        // The others are alike, and none has less than the app.
        assert!(
            rest.iter().all(|r| near(*r, rest[0]) && *r + 30 > *last),
            "{had:?}"
        );
        *last
    };
    beside(4, vec![Bursts(LOOK, LOOK, 0); 8]);
    let mut one_and_seven = vec![Always];
    one_and_seven.extend([Bursts(LOOK, LOOK, 0); 7]);
    beside(4, one_and_seven);
    beside(2, vec![Bursts(LOOK - 2_000, 2_000, 1_000); 8]);
    let made_anew = beside(2, vec![Fresh(50_000); 8]);
    assert!(near(made_anew, 330), "{made_anew}");
}

#[test]
fn a_number_goes_up_at_once_and_back_by_halves() {
    assert_eq!(number(ONE, 8 * 1000, 1000), 8 * ONE);
    // Not ready all the time: nothing is known of the others.
    assert_eq!(number(8 * ONE, 899, 1000), 8 * ONE);
    assert_eq!(number(8 * ONE, 0, 0), 8 * ONE);
    assert_eq!(number(8 * ONE, 1000, 1000), 8 * ONE - 7 * ONE / 2);
    let mut n = 64 * ONE;
    for _ in 0..16 {
        n = number(n, 1000, 1000);
    }
    assert_eq!(n, ONE, "it comes all the way");
    assert_eq!(number(ONE, u64::MAX, 1), u32::MAX);
}

#[test]
fn a_slice_is_between_the_least_and_what_was_asked() {
    assert_eq!(slice(4_000, ONE, 500), 4_000);
    assert_eq!(slice(4_000, 0, 500), 4_000);
    assert_eq!(slice(4_000, 4 * ONE, 500), 1_000);
    assert_eq!(slice(4_000, 64 * ONE, 500), 500);
    assert_eq!(slice(300, 64 * ONE, 500), 300);
    assert_eq!(slice(u64::MAX, u32::MAX, 1), slice(u64::MAX, u32::MAX, 0));
    assert_eq!(turns(1_000, 0), 256_000);
    assert_eq!(turns(u64::MAX, 1), u64::MAX);
}

#[test]
fn whoever_has_a_time_has_a_row() {
    let mut rows = vec![Share::EMPTY; 4];
    let mut shares = Shares::over(&mut rows, 100);
    for badge in 1..=4 {
        assert_eq!(shares.given(badge, 0), Some(ONE));
    }
    assert_eq!(shares.given(5, 0), None);
    shares.had(1, 0, 8_000, 1_000);
    assert!(shares.close(0, 10));
    assert_eq!(shares.number(1, 0), 8 * ONE);
    // It is remembered without a time, and others go first.
    shares.gone(1, 0, 20);
    shares.gone(2, 0, 10);
    assert_eq!(shares.given(5, 0), Some(ONE));
    assert_eq!(shares.given(1, 0), Some(8 * ONE));
    assert_eq!(shares.times(1, 0), 1);
    // Until its time is over.
    shares.gone(1, 0, 20);
    shares.close(1, 119);
    assert_eq!(shares.number(1, 0), 8 * ONE);
    shares.close(1, 120);
    assert_eq!(shares.number(1, 0), ONE);
}

#[test]
fn a_look_is_for_two_askers_of_whom_one_has_two() {
    let mut rows = vec![Share::EMPTY; 8];
    let mut shares = Shares::over(&mut rows, 100);
    let _ = (shares.given(1, 0), shares.given(1, 0));
    assert!(!shares.needs(0));
    let _ = shares.given(2, 1);
    assert!(!shares.needs(0) && !shares.needs(1));
    let _ = shares.given(2, 0);
    assert!(shares.needs(0) && !shares.needs(1));
    shares.had(1, 0, 2_000, 1_000);
    shares.close(0, 1);
    // Alone again it is looked at until its times are whole.
    shares.gone(2, 0, 2);
    assert!(shares.needs(0));
    shares.close(0, 3);
    assert_eq!(shares.number(1, 0), ONE);
    assert!(!shares.needs(0));
}
