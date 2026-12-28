//! Made up notes whose answer is known.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use super::*;
use columen_loads::AUDIO_WORK;

/// Counts of a microsecond: the rate is a thousand million.
const US: u64 = 1000;

/// A load's notes as a boot prints them: for each thread by its kind
/// and place what it noted, with windows of 200 ms for the busy.
struct Made {
    name: &'static str,
    windows: u64,
    /// How late every key is, but one of each hundred, and that one.
    keys: (u64, u64),
    /// What the audio thread's work took, by period.
    audio: fn(u64) -> u64,
    /// What a busy thread ran of a window: weight, window.
    ran: fn(u64, u64) -> u64,
    stalls: &'static [(u64, u64)],
}

const PLAIN: Made = Made {
    name: "",
    windows: 100,
    keys: (3000, 5000),
    audio: |_| 700,
    // In sevenths, with nothing lost.
    ran: |weight, _| weight * 200_000 / 7,
    stalls: &[],
};

impl Made {
    fn text(&self) -> String {
        let load = load(self.name).unwrap();
        let mut text = format!(
            "noise\nCOLUMEN-TEST run {} {:x} {:x}\r\n",
            self.name,
            US * 1_000_000,
            self.windows * 200,
        );
        for (n, thread) in load.threads.iter().enumerate() {
            let mut note = |at: u64, length: u64| {
                writeln!(text, "COLUMEN-TEST s {n:x} {:x} {:x}", at * US, length * US).unwrap();
            };
            let end = self.windows * WINDOW;
            match thread.kind {
                Kind::Audio => {
                    for p in 0..end / AUDIO_PERIOD {
                        note(p * AUDIO_PERIOD, (self.audio)(p));
                    }
                }
                Kind::Key => {
                    for k in 0..end / 15_000 {
                        let late = if k % 100 == 0 {
                            self.keys.1
                        } else {
                            self.keys.0
                        };
                        note(k * 15_000, late);
                    }
                }
                Kind::Busy => {
                    for w in 0..self.windows {
                        note(w * WINDOW, (self.ran)(u64::from(thread.weight), w));
                    }
                }
                Kind::Turns => {
                    // A millisecond each, and 3 microseconds between.
                    for turn in 0..end / 2006 {
                        note(turn * 2006 + 1003 * n as u64, 1006);
                    }
                }
                Kind::Stall => self.stalls.iter().for_each(|(at, long)| note(*at, *long)),
            }
            writeln!(text, "w {n:x} {:x}\nt {n:x} 64 0 c8", thread.weight).unwrap();
        }
        writeln!(text, "COLUMEN-TEST ran {}\nmore noise", self.name).unwrap();
        text
    }

    fn sum(&self) -> Sum {
        let runs = runs(&self.text()).unwrap();
        assert_eq!(runs.len(), 1);
        sum(&runs[0]).unwrap()
    }
}

fn near(one: f64, other: f64) -> bool {
    (one - other).abs() < 1e-3
}

#[test]
fn missed_periods_are_counted() {
    let good = Made {
        name: "audio",
        ..PLAIN
    }
    .sum();
    assert_eq!((good.periods, good.missed), (7407, Some([(0, 700.0); 2])));
    let audio = |p| match p {
        7 => 2700,
        8 => 2701,
        500 => 9000,
        _ => 600,
    };
    let bad = Made {
        name: "audio",
        audio,
        ..PLAIN
    }
    .sum();
    assert_eq!(bad.missed, Some([(2, 9000.0); 2]));
}

#[test]
fn a_stall_is_taken_off_what_it_overlaps() {
    // Period 20 is from 54 to 59 ms, and 200 from 540 to 545. A part
    // of the first stall is before the note, and the third is in none:
    // that period's work is done by then.
    let stalls = &[
        (53_000, 2000),
        (56_000, 1000),
        (542_000, 2500),
        (271_000, 900),
    ];
    let audio = |p| if p == 20 || p == 200 { 5000 } else { 600 };
    let sum = Made {
        name: "audio",
        audio,
        stalls,
        ..PLAIN
    }
    .sum();
    // 5000 less 1000 and 1000 is late still, and less 2500 is not.
    assert_eq!(sum.missed, Some([(2, 5000.0), (1, 3000.0)]));
    // Periods 20 and 200, and in the same stalls 21 (from 56.7 on) and
    // 201 (from 542.7). 100, from 270.0 to 270.6, is not one.
    assert!(near(sum.touched * 7407.0, 4.0));
}

#[test]
fn a_switch_is_from_one_look_to_the_others() {
    let turns = Made {
        name: "turns",
        ..PLAIN
    }
    .sum();
    assert_eq!(turns.switch, Some(3.0));
    // A pause in which the other did not run is none.
    let notes = |pairs: &[(u64, u64)]| Notes {
        pairs: pairs.to_vec(),
        ..Notes::default()
    };
    let one = notes(&[(100, 50), (500, 100)]);
    let other = notes(&[(0, 507), (595, 200)]);
    assert_eq!(switch(&one, &other), Some(7));
    assert_eq!(switch(&one, &notes(&[])), None);
}

#[test]
fn what_an_idle_guest_is_kept_from_is_by_the_second() {
    let stalls = &[(1000, 300), (500_000, 700)];
    let idle = Made {
        name: "idle",
        stalls,
        ..PLAIN
    }
    .sum();
    // On each of the cores, in twenty seconds.
    assert!(near(idle.kept_from.unwrap(), 50.0));
    assert!(near(idle.short, 10.0));
}

#[test]
fn work_after_the_end_is_not_the_loads() {
    // From the middle on it is a second behind: what is due in the last
    // second is done after the end.
    let late = |p| if p < 3700 { 600 } else { 1_000_000 };
    let left = |_, _| WINDOW / 2 - WINDOW * AUDIO_WORK / AUDIO_PERIOD / 6;
    let [good, bad] = [|_| 600, late].map(|audio: fn(u64) -> u64| {
        let made = Made {
            name: "audio",
            audio,
            ran: left,
            ..PLAIN
        };
        made.sum().lost.unwrap()
    });
    // What it leaves is taken from all three cores alike. Late it is
    // for a twentieth of the time, on one core.
    assert!(near(good, 0.0));
    let missing = 1.0 / 20.0 * 500.0 / 2700.0 / 3.0;
    assert!((bad - missing).abs() < 1e-3, "{bad} {missing}");
}

#[test]
fn the_keys_are_put_in_order() {
    let sum = Made {
        name: "key-1ms",
        ..PLAIN
    }
    .sum();
    assert_eq!(sum.keys[0].len(), 3 * 1333);
    assert!(near(percentile(&sum.keys[0], 0.5), 3000.0));
    assert!(near(percentile(&sum.keys[0], 1.0), 5000.0));
    let all: Vec<f64> = (1..=6000).map(f64::from).collect();
    assert!(near(percentile(&all, 0.99), 5940.0) && near(percentile(&all, 0.5), 3000.0));
    // A hundred switches of each of nine threads in twenty seconds, on
    // three cores.
    assert!(near(sum.switches, 15.0));
}

#[test]
fn an_unfair_part_is_found() {
    let good = Made {
        name: "weights",
        ..PLAIN
    }
    .sum();
    assert!(good.far.unwrap()[0] < 1e-4 && !far(&good) && good.lost.unwrap().abs() < 1e-3);
    // Over the whole: 6 in 100 from the greatest to the least.
    let ran = |weight, _| {
        weight * 200_000 / 7 + 12_000 * u64::from(weight == 1) - 12_000 * u64::from(weight == 4)
    };
    let lean = Made {
        name: "weights",
        ran,
        ..PLAIN
    }
    .sum();
    assert!(near(lean.far.unwrap()[0], 0.06) && far(&lean));
    // It leans this way for a window or a second and that way for the
    // next: nothing over the whole, and by the window nothing that is
    // judged. A tenth of the core in one window of five is a fiftieth
    // of the second.
    fn sway(weight: u64, that_way: bool) -> u64 {
        let part = weight * 200_000 / 7;
        match (weight, that_way) {
            (1, false) | (4, true) => part + 20_000,
            (1, true) | (4, false) => part - 20_000,
            _ => part,
        }
    }
    let [windows, seconds] = [
        (|weight, window| sway(weight, window % 2 == 1)) as fn(u64, u64) -> u64,
        |weight, window| sway(weight, window / 5 % 2 == 1),
    ]
    .map(|ran| {
        Made {
            name: "weights",
            ran,
            ..PLAIN
        }
        .sum()
    });
    let parts = |sum: &Sum| sum.far.unwrap().map(|part| (part * 100.0).round());
    assert_eq!((parts(&windows), far(&windows)), ([0.0, 0.0, 100.0], false));
    assert_eq!(
        (parts(&seconds), far(&seconds)),
        ([0.0, 100.0, 100.0], true)
    );
    // A twentieth of the core is nobody's, and the parts are right.
    let ran = |weight, _| weight * 190_000 / 7;
    let lost = Made {
        name: "weights",
        ran,
        ..PLAIN
    }
    .sum();
    assert!(near(lost.lost.unwrap(), 0.05) && !far(&lost));
    // The parts are held against the weights that were said.
    let mut said = runs(
        &Made {
            name: "weights",
            ..PLAIN
        }
        .text(),
    )
    .unwrap();
    for notes in said[0].threads.values_mut() {
        notes.weight = 1;
    }
    assert!(far(&super::sum(&said[0]).unwrap()));
}

#[test]
fn windows_a_stall_spoiled_say_nothing_of_the_weights() {
    // Far off in window 7 alone, in the second second.
    let ran = |weight, window| {
        if window == 7 {
            200_000 / 3
        } else {
            weight * 200_000 / 7
        }
    };
    let with = |stalls| {
        Made {
            name: "weights",
            ran,
            stalls,
            ..PLAIN
        }
        .sum()
    };
    let hundredths = |sum: &Sum| sum.far.map(|far| far.map(|part| (part * 100.0).round()));
    // The one second of twenty is far off too, by a fifth of 24 in 100
    // where the most is wanted.
    let good = with(&[(7 * WINDOW, 2000)]);
    assert_eq!(good.left_out, Some([0.0, 0.0]));
    assert_eq!(hundredths(&good).unwrap()[2], 1.0);
    // A stall of more than a hundredth of the window leaves that out,
    // and the second is kept.
    let one = with(&[(7 * WINDOW, 2001)]);
    let out = one.left_out.unwrap();
    assert!(near(out[0], 0.01) && near(out[1], 0.0));
    assert_eq!(hundredths(&one).unwrap()[2], 0.0);
    assert!(one.far.unwrap()[0] < 1e-4);
    // One of more than a hundredth of the second leaves out both.
    let both = with(&[(7 * WINDOW, 10_001)]);
    assert!(near(both.left_out.unwrap()[1], 0.05) && !far(&both));
    // Three seconds of twenty are too many to say anything.
    let many = with(&[(0, 10_001), (5 * WINDOW, 10_001), (10 * WINDOW, 10_001)]);
    assert_eq!(many.far, None);
    let mut pairs = pairs();
    pairs[1].1.insert("weights".into(), many);
    let decided = Decided::of(&pairs);
    assert_eq!((decided.weights, decided.picker()), (None, None));
}

#[test]
fn what_is_not_whole_is_refused() {
    let text = Made {
        name: "weights",
        windows: 3,
        ..PLAIN
    }
    .text();
    let of = |text: &str| runs(text).and_then(|runs| super::sum(&runs[0]));
    assert!(of(&text).is_ok());
    let without = |line: &str| {
        let lines = text.lines().filter(|l| !l.ends_with(line));
        of(&lines.collect::<Vec<_>>().join("\n"))
    };
    assert!(without("ran weights").is_err());
    assert!(without("t 4 64 0 c8").is_err());
    assert!(of(&text.replace("t 4 64 0 c8", "t 4 64 1 c8")).is_err());
    let second = format!("s 2 {:x} {:x}", WINDOW * US, 4 * 200_000 / 7 * US);
    assert!(without(&second).is_err());
    assert!(of(&text.replace(&second, "s 2 x")).is_err());
    assert!(of(&text.replace("weights", "nothing")).is_err());
}

/// Three pairs in which nothing is wrong.
fn pairs() -> Vec<(Side, Side)> {
    let one = |name, change: fn(Made) -> Made| {
        let made = change(Made { name, ..PLAIN });
        (name.to_owned(), made.sum())
    };
    let missing: fn(Made) -> Made = |made| Made {
        audio: |_| 9000,
        ..made
    };
    let late: fn(Made) -> Made = |made| Made {
        keys: (90_000, 200_000),
        ..made
    };
    let same: fn(Made) -> Made = |made| made;
    // Two share what the keys' work leaves of a window.
    let key: fn(Made) -> Made = |made| Made {
        ran: |_, _| (WINDOW - WINDOW * KEY_WORK / 15_000) / 2,
        ..made
    };
    let here = [
        one("audio", same),
        one("audio-undeclared", missing),
        one("key-4ms", key),
        one("key-2ms", key),
        one("key-1ms", key),
        one("key-above", key),
        one("key-bad", late),
        one("weights", same),
        one("turns", same),
        one("idle", same),
    ];
    let there = [
        one("audio", same),
        one("audio-undeclared", missing),
        one("key", key),
        one("key-free", key),
        one("weights", same),
        one("weights-free", same),
        one("key-bad", late),
        one("turns", same),
        one("idle", same),
    ];
    let mut pair: (Side, Side) = (here.into(), there.into());
    for side in [&mut pair.0, &mut pair.1] {
        let host = Sum {
            kept_from: Some(0.0),
            ..Sum::default()
        };
        side.insert(HOST.into(), host);
    }
    vec![pair; 3]
}

fn late(pairs: &mut [(Side, Side)], name: &str) {
    for (here, _) in pairs {
        here.get_mut(name).unwrap().keys[1] = vec![12_000.0; 100];
    }
}

#[test]
fn nothing_wrong_asks_for_nothing() {
    let decided = Decided::of(&pairs());
    assert_eq!(
        (decided.alike, decided.ticks_alike),
        (Some(true), Some(true))
    );
    assert_eq!(decided.promise, Some(true));
    assert_eq!(decided.promise_shown, Some(true));
    assert_eq!(decided.keys, [Some(false); 3]);
    assert_eq!(decided.dear, Some(false));
    assert_eq!(decided.weights, Some(false));
    assert_eq!(decided.moving, Some(false));
    assert_eq!(decided.bad_found, [Some(true); 2]);
    assert_eq!(decided.picker(), Some(false));
}

#[test]
fn late_keys_ask_for_a_picker_only_with_every_slice() {
    let mut pairs = pairs();
    late(&mut pairs, "key-4ms");
    late(&mut pairs, "key-2ms");
    assert_eq!(Decided::of(&pairs).picker(), Some(false));
    // The slice that helps is too dear, and a level does not help.
    let mut dear = pairs.clone();
    late(&mut dear, "key-above");
    for (here, _) in &mut dear {
        here.get_mut("key-1ms").unwrap().switches = 3400.0;
    }
    assert_eq!(Decided::of(&dear).picker(), Some(true));
    late(&mut pairs, "key-1ms");
    // A level is the answer, if it is one in every pair.
    assert_eq!(Decided::of(&pairs).picker(), Some(false));
    let slow = pairs[0].0["key-4ms"].clone();
    pairs[0].0.insert("key-above".into(), slow);
    assert_eq!(Decided::of(&pairs).picker(), None);
    late(&mut pairs, "key-above");
    assert_eq!(Decided::of(&pairs).picker(), Some(true));
    // In two pairs of three it is chance.
    pairs[1].0.get_mut("key-1ms").unwrap().keys[1] = vec![1000.0; 100];
    assert_eq!(Decided::of(&pairs).picker(), Some(false));
}

#[test]
fn later_takes_both_twice_and_two_milliseconds() {
    let of = |late: f64| Sum {
        keys: [vec![], vec![late; 10]],
        ..Sum::default()
    };
    assert!(!later(&of(1500.0), &of(100.0)));
    assert!(!later(&of(9000.0), &of(5000.0)));
    assert!(later(&of(2101.0), &of(100.0)) && later(&of(10_001.0), &of(5000.0)));
}

#[test]
fn unfair_parts_ask_for_one_unless_both_have_them() {
    let mut pairs = pairs();
    for (here, _) in &mut pairs {
        here.get_mut("weights").unwrap().far = Some([0.01, 0.02, 0.0]);
    }
    assert_eq!(Decided::of(&pairs).picker(), Some(true));
    for (_, there) in &mut pairs {
        there.get_mut("weights").unwrap().far = Some([0.06, 0.0, 0.0]);
    }
    let decided = Decided::of(&pairs);
    assert_eq!(
        (decided.picker(), decided.moving),
        (Some(false), Some(true))
    );
}

#[test]
fn rules_that_do_not_fire_decide_nothing() {
    let mut pairs = pairs();
    for (here, _) in &mut pairs {
        let good = here["key-1ms"].clone();
        here.insert("key-bad".into(), good);
    }
    assert_eq!(Decided::of(&pairs).picker(), None);
    // And neither does a run that is not there.
    let mut pairs = super::tests::pairs();
    pairs[2].1.remove("weights");
    assert_eq!(Decided::of(&pairs).picker(), None);
    assert_eq!(Decided::of(&[]).picker(), None);
}

#[test]
fn guests_the_host_treats_unlike_decide_nothing() {
    let changed = |change: fn(&mut Side)| {
        let mut pairs = pairs();
        change(&mut pairs[1].1);
        Decided::of(&pairs)
    };
    let idle =
        |kept: f64| move |side: &mut Side| side.get_mut(HOST).unwrap().kept_from = Some(kept);
    // As good as nothing, on both.
    let mut some = pairs();
    idle(99.0)(&mut some[0].0);
    assert_eq!(Decided::of(&some).alike, Some(true));
    idle(300.0)(&mut some[0].0);
    assert_eq!(Decided::of(&some).alike, Some(false));
    assert_eq!(Decided::of(&some).picker(), None);
    idle(160.0)(&mut some[0].1);
    assert_eq!(Decided::of(&some).alike, Some(true));
    let touched = changed(|side| side.get_mut("key").unwrap().touched = 0.04);
    assert_eq!((touched.alike, touched.picker()), (Some(false), None));
    // The windows of the weights are touched all the time.
    let windows = changed(|side| side.get_mut("weights").unwrap().touched = 1.0);
    assert_eq!(windows.alike, Some(true));
    // The host has to have been asked.
    let unknown = changed(|side| drop(side.remove(HOST)));
    assert_eq!((unknown.alike, unknown.picker()), (None, None));
    // A tick is to be explained, and forbids nothing.
    let ticks = changed(|side| side.get_mut("idle").unwrap().short = 100.0);
    assert_eq!(
        (ticks.ticks_alike, ticks.picker()),
        (Some(false), Some(false))
    );
}

#[test]
fn both_sides_have_to_find_the_bad_slices() {
    let mut pairs = pairs();
    let good = pairs[2].1["key"].clone();
    pairs[2].1.insert("key-bad".into(), good);
    let decided = Decided::of(&pairs);
    assert_eq!(decided.bad_found, [Some(true), Some(false)]);
    assert_eq!(decided.picker(), None);
}

#[test]
fn a_period_missed_for_a_stall_breaks_no_promise() {
    let mut pairs = pairs();
    let promise = [(0, 2600.0), (1, 2800.0)].map(|without| {
        pairs[0].0.get_mut("audio").unwrap().missed = Some([(1, 3000.0), without]);
        Decided::of(&pairs).promise
    });
    assert_eq!(promise, [Some(true), Some(false)]);
}
