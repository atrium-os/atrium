//! The threads on a machine that is made up: what it does to them is
//! known, and so what they are to note.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
extern crate std;

use super::*;
use std::cell::Cell;
use std::vec;
use std::vec::Vec;

/// A counter of a million counts a second that goes on by one with
/// each look, a thread that wakes late by what is asked, and times it
/// is off its core.
struct Made {
    now: Cell<u64>,
    late: u64,
    off: Vec<(u64, u64)>,
}

impl Made {
    fn of(late: u64, off: &[(u64, u64)]) -> Made {
        Made {
            now: Cell::new(0),
            late,
            off: off.to_vec(),
        }
    }
}

impl Machine for Made {
    fn now(&self) -> u64 {
        let mut now = self.now.get() + 1;
        for (from, to) in &self.off {
            if (*from..*to).contains(&now) {
                now = *to;
            }
        }
        self.now.set(now);
        now
    }

    fn sleep(&self, until: u64) {
        if until > self.now.get() {
            self.now.set(until + self.late);
        }
    }
}

fn noted(machine: &Made, kind: Kind, end: u64) -> (Vec<(u64, u64)>, u64) {
    let mut pairs = vec![(0, 0); MOST_NOTES];
    let mut room = Room::over(&mut pairs);
    let span = Span {
        rate: 1_000_000,
        start: 1000,
        end: 1000 + end,
    };
    let Counted { off, short } = run(machine, (3, thread(kind, 0, 1)), span, &mut room);
    assert_eq!((room.lost(), short), (0, 0));
    (room.pairs().to_vec(), off)
}

#[test]
fn an_audio_thread_notes_each_period_and_catches_up() {
    // Off its core over the end of the third period: that is late, and
    // the next begins at once.
    let machine = Made::of(10, &[(1000 + 5600, 1000 + 8300)]);
    let (pairs, off) = noted(&machine, Kind::Audio, 5 * AUDIO_PERIOD);
    let at: Vec<u64> = pairs.iter().map(|p| p.0).collect();
    assert_eq!(at, [0, 2700, 5400, 8100, 10800]);
    let took: Vec<u64> = pairs.iter().map(|p| p.1).collect();
    assert!((505..520).contains(&took[0]), "{took:?}");
    assert!((3200..3230).contains(&took[2]), "{took:?}");
    assert!(took[2] > AUDIO_PERIOD);
    assert!((1005..1050).contains(&took[3]), "{took:?}");
    assert!((505..520).contains(&took[4]), "{took:?}");
    assert_eq!(off, 1);
}

#[test]
fn a_key_notes_how_late_it_woke() {
    let (pairs, off) = noted(&Made::of(321, &[]), Kind::Key, 10_000_000);
    assert!(pairs.len() > 500 && off == 0);
    assert!(pairs.iter().all(|p| p.1 == 322));
    let (least, most) = KEY_SLEEP;
    let gaps = pairs.windows(2).map(|w| w[1].0 - w[0].0);
    let gaps: Vec<u64> = gaps.collect();
    assert!(gaps.iter().all(|g| (least..most + 1000).contains(g)));
    // And they are not all alike.
    let mean = gaps.iter().sum::<u64>() / u64::try_from(gaps.len()).unwrap();
    assert!((14_500..16_500).contains(&mean), "{mean}");
    assert!(gaps.iter().any(|g| *g < 9000) && gaps.iter().any(|g| *g > 21_000));
}

#[test]
fn a_busy_thread_notes_what_it_ran_in_each_window() {
    // Half of the second window away, and all of the fourth.
    let away = [
        (1000 + 250_000, 1000 + 350_000),
        (1000 + 590_000, 1000 + 810_000),
    ];
    let (pairs, off) = noted(&Made::of(0, &away), Kind::Busy, 1_000_000);
    let at: Vec<u64> = pairs.iter().map(|p| p.0).collect();
    assert_eq!(at, [0, 200_000, 400_000, 600_000, 800_000]);
    let near = |ran: u64, want: u64| ran.abs_diff(want) < 10;
    let ran: Vec<u64> = pairs.iter().map(|p| p.1).collect();
    assert!(near(ran[0], 200_000) && near(ran[1], 100_000), "{ran:?}");
    assert!(near(ran[2], 190_000) && ran[3] == 0, "{ran:?}");
    assert!(near(ran[4], 190_000), "{ran:?}");
    assert_eq!(off, 2);
}

#[test]
fn a_rest_is_no_window() {
    let (pairs, _) = noted(&Made::of(0, &[]), Kind::Busy, 600_003);
    assert_eq!(pairs.len(), 3);
}

#[test]
fn the_stall_probe_notes_long_steps_alone() {
    let away = [(3000, 3040), (5000, 5060), (9000, 12_000)];
    let (pairs, _) = noted(&Made::of(0, &away), Kind::Stall, 100_000);
    assert_eq!(pairs.len(), 2);
    assert!(pairs[0].1.abs_diff(60) < 3 && pairs[1].1.abs_diff(3000) < 3);
    assert_eq!(pairs[1].0 + 1000, 8999);
}

#[test]
fn turns_are_noted_from_look_to_look() {
    let away = [(3000, 3030), (5000, 9000)];
    let (pairs, off) = noted(&Made::of(0, &away), Kind::Turns, 100_000);
    assert_eq!(pairs, [(1999, 31), (3999, 4001)]);
    assert_eq!(off, 2);
}

#[test]
fn short_steps_are_counted_and_its_own() {
    // One of 21 and one of 13; one of 5 is nothing.
    let away = [(3000, 3019), (5000, 5012), (7000, 7004), (8000, 8030)];
    let machine = Made::of(0, &away);
    let mut pairs = [(0, 0); 8];
    let mut room = Room::over(&mut pairs);
    let span = Span {
        rate: 1_000_000,
        start: 1000,
        end: 201_000,
    };
    let counted = run(&machine, (0, thread(Kind::Busy, 0, 1)), span, &mut room);
    assert_eq!(counted, Counted { off: 1, short: 2 });
    assert!(room.pairs()[0].1.abs_diff(200_000 - 31) < 3);
}

#[test]
fn what_there_is_no_room_for_is_counted() {
    let mut pairs = [(0, 0); 2];
    let mut room = Room::over(&mut pairs);
    for n in 0..5 {
        room.note(n, n);
    }
    assert_eq!((room.pairs(), room.lost()), (&[(0, 0), (1, 1)][..], 3));
}

#[test]
fn the_loads_have_room_and_leave_the_spare_core() {
    for load in LOADS {
        for t in load.threads {
            assert!(t.kind == Kind::Stall || t.core != SPARE);
            assert!(t.kind != Kind::Stall || t.core == SPARE || load == IDLE);
        }
        let micros = load.millis * 1000;
        assert_eq!(micros % WINDOW, 0);
        let most = load.threads.iter().map(|t| match t.kind {
            Kind::Audio => micros / AUDIO_PERIOD,
            Kind::Key => micros / KEY_SLEEP.0,
            // Of the shortest slice there is.
            Kind::Turns => load.millis,
            Kind::Busy | Kind::Stall => micros / WINDOW,
        });
        assert!(most.max().unwrap() < u64::try_from(MOST_NOTES).unwrap());
    }
    assert_eq!(AUDIO.millis * 1000 / AUDIO_PERIOD, 10_000);
}

#[test]
fn a_kind_is_its_word() {
    let kinds = (0..100).filter_map(|raw| Kind::from_raw(raw).map(|k| (raw, k)));
    let kinds: Vec<_> = kinds.collect();
    assert_eq!(kinds.len(), 5);
    assert!(kinds.iter().all(|(raw, k)| k.raw() == *raw));
}
