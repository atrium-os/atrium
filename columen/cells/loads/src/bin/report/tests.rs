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
            "noise\nCOLUMEN-TEST run {} {:x}\r\n",
            self.name,
            US * 1_000_000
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
                Kind::Stall => self.stalls.iter().for_each(|(at, long)| note(*at, *long)),
            }
            writeln!(text, "w {n:x} {:x}\nt {n:x} 64 0", thread.weight).unwrap();
        }
        writeln!(text, "COLUMEN-TEST ran {}\nmore noise", self.name).unwrap();
        text
    }

    fn sum(&self) -> Sum {
        let runs = runs(&self.text()).unwrap();
        assert_eq!(runs.len(), 1);
        sum(&runs[0], false).unwrap()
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
    assert_eq!(good.audio, Some((7407, 0, 700.0)));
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
    assert_eq!(bad.audio, Some((7407, 2, 9000.0)));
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
        made.sum().lost
    });
    // What it leaves is taken from all three cores alike. Late it is
    // for a twentieth of the time, on one core.
    assert!(near(good, 0.0));
    let missing = 1.0 / 20.0 * 500.0 / 2700.0 / 3.0;
    assert!((bad - missing).abs() < 1e-3, "{bad} {missing}");
}

#[test]
fn a_stalled_window_is_left_out() {
    // 900 and 200 microseconds in one window, then 900 in one alone,
    // then 1.5 ms over a border: under a millisecond on either side.
    let stalls = &[
        (50_000, 900),
        (90_000, 200),
        (450_000, 900),
        (799_250, 1500),
    ];
    let audio = |p| if p == 20 || p == 200 { 5000 } else { 600 };
    let sum = Made {
        name: "audio",
        audio,
        stalls,
        ..PLAIN
    }
    .sum();
    assert_eq!(sum.windows, (100, 1));
    // Period 20 was in the first window, and period 200 was not. The
    // first window has 75 of them.
    assert_eq!(sum.audio, Some((7407 - 75, 1, 5000.0)));
    let made = Made {
        name: "audio",
        stalls,
        ..PLAIN
    };
    let run = &runs(&made.text()).unwrap()[0];
    assert_eq!(super::sum(run, true).unwrap().windows, (100, 0));
}

#[test]
fn the_keys_are_put_in_order() {
    let sum = Made {
        name: "key-1ms",
        ..PLAIN
    }
    .sum();
    assert_eq!(sum.keys.len(), 3 * 1333);
    assert!(near(percentile(&sum.keys, 0.5), 3000.0));
    assert!(near(percentile(&sum.keys, 1.0), 5000.0));
    let all: Vec<f64> = (1..=6000).map(f64::from).collect();
    assert!(near(percentile(&all, 0.99), 5940.0) && near(percentile(&all, 0.5), 3000.0));
    // A hundred switches of each thread in twenty seconds.
    assert!(near(sum.switches, 50.0));
}

#[test]
fn an_unfair_part_is_found() {
    let good = Made {
        name: "weights",
        ..PLAIN
    }
    .sum();
    assert!(good.far.unwrap().0 < 1e-4 && !far(&good) && good.lost.abs() < 1e-3);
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
    assert!(near(lean.far.unwrap().0, 0.06) && far(&lean));
    // It leans this way and that: nothing over the whole.
    let ran = |weight, window| match (weight, window % 2) {
        (1, 0) | (4, 1) => weight * 200_000 / 7 + 12_000,
        (1, 1) | (4, 0) => weight * 200_000 / 7 - 12_000,
        _ => weight * 200_000 / 7,
    };
    let sway = Made {
        name: "weights",
        ran,
        ..PLAIN
    }
    .sum();
    assert!(sway.far.unwrap().0 < 1e-3 && near(sway.far.unwrap().1, 1.0) && far(&sway));
    // A twentieth of the core is nobody's, and the parts are right.
    let ran = |weight, _| weight * 190_000 / 7;
    let lost = Made {
        name: "weights",
        ran,
        ..PLAIN
    }
    .sum();
    assert!(near(lost.lost, 0.05) && !far(&lost));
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
    assert!(far(&super::sum(&said[0], false).unwrap()));
}

#[test]
fn what_is_not_whole_is_refused() {
    let text = Made {
        name: "weights",
        windows: 3,
        ..PLAIN
    }
    .text();
    let of = |text: &str| runs(text).and_then(|runs| super::sum(&runs[0], false));
    assert!(of(&text).is_ok());
    let without = |line: &str| {
        let lines = text.lines().filter(|l| !l.ends_with(line));
        of(&lines.collect::<Vec<_>>().join("\n"))
    };
    assert!(without("ran weights").is_err());
    assert!(without("t 4 64 0").is_err());
    assert!(of(&text.replace("t 4 64 0", "t 4 64 1")).is_err());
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
        one("key-bad", late),
        one("weights", same),
    ];
    let there = [
        one("audio", same),
        one("audio-undeclared", missing),
        one("key", key),
        one("key-free", key),
        one("weights", same),
        one("weights-free", same),
    ];
    vec![(here.into(), there.into()); 3]
}

fn late(pairs: &mut [(Side, Side)], name: &str) {
    for (here, _) in pairs {
        here.get_mut(name).unwrap().keys = vec![12_000.0; 100];
    }
}

#[test]
fn nothing_wrong_asks_for_nothing() {
    let decided = Decided::of(&pairs());
    assert_eq!(decided.promise, Some(true));
    assert_eq!(decided.promise_shown, Some(true));
    assert_eq!(decided.keys, [Some(false); 3]);
    assert_eq!(decided.dear, Some(false));
    assert_eq!(decided.weights, Some(false));
    assert_eq!(decided.moving, Some(false));
    assert_eq!(decided.bad_found, Some(true));
    assert_eq!(decided.picker(), Some(false));
}

#[test]
fn late_keys_ask_for_a_picker_only_with_every_slice() {
    let mut pairs = pairs();
    late(&mut pairs, "key-4ms");
    late(&mut pairs, "key-2ms");
    assert_eq!(Decided::of(&pairs).picker(), Some(false));
    // The slice that helps is too dear.
    let mut dear = pairs.clone();
    for (here, _) in &mut dear {
        here.get_mut("key-1ms").unwrap().lost = 0.011;
    }
    assert_eq!(Decided::of(&dear).picker(), Some(true));
    late(&mut pairs, "key-1ms");
    assert_eq!(Decided::of(&pairs).picker(), Some(true));
    // In two pairs of three it is chance.
    pairs[1].0.get_mut("key-1ms").unwrap().keys = vec![1000.0; 100];
    assert_eq!(Decided::of(&pairs).picker(), Some(false));
}

#[test]
fn later_takes_both_twice_and_two_milliseconds() {
    let of = |late: f64| Sum {
        keys: vec![late; 10],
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
        here.get_mut("weights").unwrap().far = Some((0.01, 0.02));
    }
    assert_eq!(Decided::of(&pairs).picker(), Some(true));
    for (_, there) in &mut pairs {
        there.get_mut("weights").unwrap().far = Some((0.06, 0.0));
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
