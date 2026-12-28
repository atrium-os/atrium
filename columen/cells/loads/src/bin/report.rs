//! What the notes of the loads come to, on both sides, and what is
//! decided from it by the rules that were written before there were
//! any (docs/spec/columen-scheduler.md §17).
//!
//! `columen-loads-report COLUMEN LAMINAR [COLUMEN LAMINAR ...]`: what
//! each boot printed, in pairs. With `--try` first no window is left
//! out: for the software machine, which stalls in every one.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    reason = "a program for a person at a terminal: numbers of at most some hours in counts, made into fractions"
)]

#[cfg(target_os = "none")]
compile_error!("the report is a program for the host: build the cell with --bin columen-loads");

use columen_loads::{Kind, Load, Span, AUDIO, AUDIO_PERIOD, KEY, KEY_WORK, WEIGHTS, WINDOW};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process::ExitCode;

/// A window in which the stall probe missed so much, in microseconds,
/// is left out.
const STALLED: u64 = 1_000;
/// The 99th of 100 has to be so many microseconds later, and
/// [`TIMES`] as late, to be clearly worse.
const LATER: f64 = 2_000.0;
/// See [`LATER`].
const TIMES: f64 = 2.0;
/// A part so far from its weight is too far.
const FAR: f64 = 0.05;
/// So many of the windows may have a part that is.
const FAR_WINDOWS: f64 = 0.01;
/// What of a core may be nobody's with the shortest slice.
const LOST: f64 = 0.01;

/// The names a load has with each of its slices.
const SLICES: [&str; 3] = ["key-4ms", "key-2ms", "key-1ms"];

/// What one thread noted.
#[derive(Clone, Default, Debug)]
struct Notes {
    weight: u64,
    pairs: Vec<(u64, u64)>,
    off: u64,
    /// Whether it said all, and there was room for it.
    whole: bool,
}

/// One load, run once.
#[derive(Clone, Debug)]
struct Run {
    name: String,
    rate: u64,
    threads: BTreeMap<u64, Notes>,
    ended: bool,
}

/// The runs in what a boot printed. Whatever is not of them is passed
/// over, but not a line of a run that cannot be read.
fn runs(text: &str) -> Result<Vec<Run>, String> {
    let mut runs: Vec<Run> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim_end();
        let line = line.strip_prefix("COLUMEN-TEST ").unwrap_or(line);
        let mut words = line.split(' ');
        let what = words.next().unwrap_or("");
        if !matches!(what, "run" | "w" | "s" | "t" | "ran") {
            continue;
        }
        let bad = || format!("line {}: {line}", n + 1);
        let words: Vec<&str> = words.collect();
        let hex = |n: usize| {
            let word = words.get(n).ok_or_else(bad)?;
            u64::from_str_radix(word, 16).map_err(|_| bad())
        };
        if what == "run" {
            runs.push(Run {
                name: (*words.first().ok_or_else(bad)?).to_owned(),
                rate: hex(1)?,
                threads: BTreeMap::new(),
                ended: false,
            });
            continue;
        }
        let run = runs.last_mut().ok_or_else(bad)?;
        if what == "ran" {
            run.ended = words.first() == Some(&run.name.as_str());
            continue;
        }
        let thread = run.threads.entry(hex(0)?).or_default();
        match what {
            "w" => thread.weight = hex(1)?,
            "s" => thread.pairs.push((hex(1)?, hex(2)?)),
            _ => (thread.off, thread.whole) = (hex(1)?, hex(2)? == 0),
        }
    }
    Ok(runs)
}

/// The load a run is of.
fn load(name: &str) -> Option<Load> {
    let first = name.split('-').next()?;
    [AUDIO, KEY, WEIGHTS]
        .into_iter()
        .find(|load| load.name == first)
}

/// What a run comes to.
#[derive(Clone, PartialEq, Debug, Default)]
struct Sum {
    /// Windows there were, and those left out.
    windows: (usize, usize),
    /// Periods, those not done in time, and the longest in
    /// microseconds.
    audio: Option<(usize, usize, f64)>,
    /// How late each key was, in microseconds, in order.
    keys: Vec<f64>,
    /// The largest distance of a part from its weight, over the whole,
    /// and of how many of the windows it was too far.
    far: Option<(f64, f64)>,
    /// What of the cores was nobody's of the load.
    lost: f64,
    /// How often a second a thread was put off a core.
    switches: f64,
}

/// Of `sorted` the one that `part` of them are not beyond.
fn percentile(sorted: &[f64], part: f64) -> f64 {
    let at = (sorted.len() as f64 * part).ceil() as usize;
    sorted.get(at.saturating_sub(1)).copied().unwrap_or(0.0)
}

/// What a run comes to; with nothing left out for a stall if `all`.
fn sum(run: &Run, all: bool) -> Result<Sum, String> {
    let no = |why: &str| format!("{}: {why}", run.name);
    let load = load(&run.name).ok_or_else(|| no("no such load"))?;
    if !run.ended {
        return Err(no("not run to its end"));
    }
    let span = Span {
        rate: run.rate,
        start: 0,
        end: 0,
    };
    let window = span.counts(WINDOW);
    if window == 0 {
        return Err(no("no rate"));
    }
    let micros = |counts: u64| counts as f64 * 1e6 / run.rate as f64;
    let threads: Vec<_> = (0u64..)
        .zip(load.threads)
        .map(|(n, thread)| {
            let notes = run.threads.get(&n).filter(|notes| notes.whole);
            notes
                .map(|notes| (thread, notes))
                .ok_or_else(|| no(&format!("thread {n} did not say all")))
        })
        .collect::<Result<_, _>>()?;
    if run.threads.len() != threads.len() {
        return Err(no("a thread too many"));
    }
    let of = |kind| threads.iter().filter(move |(t, _)| t.kind == kind);

    // Every busy thread has a note for every window.
    let count = of(Kind::Busy).map(|(_, notes)| notes.pairs.len()).max();
    let count = count.unwrap_or(0);
    let begins = |n: usize| n as u64 * window;
    for (_, notes) in of(Kind::Busy) {
        let there = notes.pairs.iter().enumerate();
        if notes.pairs.len() != count || !there.clone().all(|(n, (at, _))| *at == begins(n)) {
            return Err(no("windows are missing"));
        }
    }
    let mut stalled = vec![0u64; count];
    for (at, length) in of(Kind::Stall).flat_map(|(_, notes)| &notes.pairs) {
        for (n, sum) in stalled.iter_mut().enumerate() {
            let from = (*at).max(begins(n));
            let to = (at + length).min(begins(n + 1));
            *sum += to.saturating_sub(from);
        }
    }
    let kept: Vec<bool> = stalled
        .iter()
        .map(|sum| all || *sum < span.counts(STALLED))
        .collect();
    let left = kept.iter().filter(|kept| **kept).count();
    if left == 0 {
        return Err(no("no window is left"));
    }
    // A note is of the window it is due in and of the one it ends in.
    let counts = |(at, length): &&(u64, u64)| {
        [*at, at + length].iter().all(|at| {
            let n = usize::try_from(at / window).unwrap_or(usize::MAX);
            kept.get(n).copied().unwrap_or(true)
        })
    };

    let mut sum = Sum {
        windows: (count, count - left),
        ..Sum::default()
    };
    if let Some((_, notes)) = of(Kind::Audio).next() {
        let took: Vec<u64> = notes.pairs.iter().filter(counts).map(|p| p.1).collect();
        let missed = took.iter().filter(|t| **t > span.counts(AUDIO_PERIOD));
        let longest = took.iter().max().copied().unwrap_or(0);
        sum.audio = Some((took.len(), missed.count(), micros(longest)));
    }
    let keys = of(Kind::Key).flat_map(|(_, notes)| notes.pairs.iter().filter(counts));
    sum.keys = keys.map(|p| micros(p.1)).collect();
    sum.keys.sort_unstable_by(f64::total_cmp);

    let mut cores: BTreeMap<u32, Vec<&Notes>> = BTreeMap::new();
    for (thread, notes) in of(Kind::Busy) {
        cores.entry(thread.core).or_default().push(notes);
    }
    // Of these windows, what each of a core's threads ran.
    let ran = |notes: &Notes, windows: &[usize]| -> f64 {
        let ran = windows.iter().filter_map(|n| notes.pairs.get(*n));
        ran.map(|p| p.1).sum::<u64>() as f64
    };
    let all: Vec<usize> = (0..count).filter(|n| kept.get(*n) == Some(&true)).collect();
    if load.name == WEIGHTS.name {
        let furthest = |windows: &[usize]| {
            let mut furthest = 0.0f64;
            for core in cores.values() {
                let weights: u64 = core.iter().map(|notes| notes.weight).sum();
                let together: f64 = core.iter().map(|notes| ran(notes, windows)).sum();
                for notes in core {
                    let part = ran(notes, windows) / together.max(1.0);
                    let wants = notes.weight as f64 / weights as f64;
                    furthest = furthest.max((part - wants).abs());
                }
            }
            furthest
        };
        let too_far = all.iter().filter(|n| furthest(&[**n]) > FAR).count();
        sum.far = Some((furthest(&all), too_far as f64 / left as f64));
    }
    let busy: f64 = cores.values().flatten().map(|n| ran(n, &all)).sum();
    // The others' work is not noted by the window but known. An audio
    // thread that is behind does some of it after the end.
    let end = begins(count);
    let within = |notes: &Notes| {
        let pairs = notes.pairs.iter().filter(counts);
        pairs.filter(|(at, length)| at + length <= end).count() as f64
    };
    let periods: f64 = of(Kind::Audio).map(|(_, notes)| within(notes)).sum();
    let known = sum.keys.len() as f64 * span.counts(KEY_WORK) as f64
        + periods * span.counts(columen_loads::AUDIO_WORK) as f64;
    let time = (cores.len() * left) as f64 * window as f64;
    sum.lost = 1.0 - (busy + known) / time;
    let off: u64 = threads.iter().map(|(_, notes)| notes.off).sum();
    sum.switches = off as f64 * run.rate as f64 / (count as f64 * window as f64);
    Ok(sum)
}

/// A key is clearly later on the first side.
fn later(one: &Sum, other: &Sum) -> bool {
    let [one, other] = [one, other].map(|sum| percentile(&sum.keys, 0.99));
    one > other * TIMES && one > other + LATER
}

/// Parts are too far from their weights.
fn far(sum: &Sum) -> bool {
    sum.far
        .is_some_and(|(whole, windows)| whole > FAR || windows > FAR_WINDOWS)
}

/// And on the first side alone.
fn farther(one: &Sum, other: &Sum) -> bool {
    far(one) && !far(other)
}

/// A side's runs of one boot, by their names.
type Side = BTreeMap<String, Sum>;

/// Whether it is so in each of the pairs; nothing if one of them lacks
/// a run.
fn each(pairs: &[(Side, Side)], one: impl Fn(&(Side, Side)) -> Option<bool>) -> Option<bool> {
    let all: Option<Vec<bool>> = pairs.iter().map(one).collect();
    all.filter(|all| !all.is_empty())
        .map(|all| all.iter().all(|so| *so))
}

/// What is decided.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Decided {
    /// Every period was in time here, and without a promise some were
    /// not, on either side.
    promise: Option<bool>,
    promise_shown: Option<bool>,
    /// With each of the slices, from the longest: a key is later here.
    keys: [Option<bool>; 3],
    /// The shortest slice costs too much.
    dear: Option<bool>,
    /// The parts are farther from the weights here.
    weights: Option<bool>,
    /// The rules find the picker that is bad on purpose.
    bad_found: Option<bool>,
    /// Laminar is clearly worse when it may not move threads.
    moving: Option<bool>,
}

impl Decided {
    fn of(pairs: &[(Side, Side)]) -> Decided {
        let held = |name: &str| {
            each(pairs, |(here, there)| {
                Some(later(here.get(name)?, there.get("key")?))
            })
        };
        let missed = |side: &Side, name: &str| Some(side.get(name)?.audio?.1);
        let [long, middle, short] = SLICES;
        let keys_move = each(pairs, |(_, there)| {
            Some(later(there.get("key")?, there.get("key-free")?))
        });
        let parts_move = each(pairs, |(_, there)| {
            Some(farther(there.get("weights")?, there.get("weights-free")?))
        });
        Decided {
            promise: each(pairs, |(here, _)| Some(missed(here, "audio")? == 0)),
            promise_shown: each(pairs, |(here, there)| {
                let name = "audio-undeclared";
                Some(missed(here, name)? > 0 && missed(there, name)? > 0)
            }),
            keys: [held(long), held(middle), held(short)],
            dear: each(pairs, |(here, _)| Some(here.get(short)?.lost > LOST)),
            weights: each(pairs, |(here, there)| {
                Some(farther(here.get("weights")?, there.get("weights")?))
            }),
            bad_found: held("key-bad"),
            moving: keys_move.zip(parts_move).map(|(keys, parts)| keys || parts),
        }
    }

    /// Whether a picker is to be asked for in the kernel; nothing if it
    /// cannot be said.
    fn picker(&self) -> Option<bool> {
        // Rules that have not been shown to fire decide nothing.
        self.bad_found.filter(|found| *found)?;
        let [long, middle, short] = self.keys;
        // The shortest slice helps only if it can be paid.
        let keys = long? && middle? && (short? || self.dear?);
        Some(keys || self.weights?)
    }
}

/// A side's numbers, a line for each run.
fn table(side: &Side) -> String {
    let mut text = String::new();
    for (name, sum) in side {
        let _ = write!(
            text,
            "  {name:<17} {:>3} of {:>3} windows left out, {:>5.0} switches a second, {:>5.2} of 100 lost",
            sum.windows.1, sum.windows.0, sum.switches, sum.lost * 100.0
        );
        if let Some((periods, missed, longest)) = sum.audio {
            let _ = write!(
                text,
                "; {missed} of {periods} periods missed, longest {longest:.0} us"
            );
        }
        if !sum.keys.is_empty() {
            let [middle, most, all] = [0.5, 0.99, 1.0].map(|part| percentile(&sum.keys, part));
            let _ = write!(
                text,
                "; {} keys, middle {middle:.0} us, 99th {most:.0}, longest {all:.0}",
                sum.keys.len()
            );
        }
        if let Some((whole, windows)) = sum.far {
            let _ = write!(
                text,
                "; {:.1} of 100 from the weights at most, too far in {:.1} of 100 windows",
                whole * 100.0,
                windows * 100.0
            );
        }
        text.push('\n');
    }
    text
}

/// The same for the keys of all the boots together.
fn together<'a>(sides: impl Iterator<Item = &'a Side>) -> String {
    let mut keys: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for (name, sum) in sides.flatten() {
        keys.entry(name).or_default().extend(&sum.keys);
    }
    let mut text = String::new();
    for (name, mut all) in keys.into_iter().filter(|(_, all)| !all.is_empty()) {
        all.sort_unstable_by(f64::total_cmp);
        let [middle, most, last] = [0.5, 0.99, 1.0].map(|part| percentile(&all, part));
        let _ = writeln!(
            text,
            "  {name:<17} {} keys, middle {middle:.0} us, 99th {most:.0}, longest {last:.0}",
            all.len()
        );
    }
    text
}

fn side(path: &str, all: bool) -> Result<Side, String> {
    let text = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let runs = runs(&String::from_utf8_lossy(&text)).map_err(|e| format!("{path}: {e}"))?;
    let mut side = Side::new();
    for run in &runs {
        let sum = sum(run, all).map_err(|e| format!("{path}: {e}"))?;
        if side.insert(run.name.clone(), sum).is_some() {
            return Err(format!("{path}: {} is there twice", run.name));
        }
    }
    Ok(side)
}

fn report(paths: &[String]) -> Result<(), String> {
    let (all, paths) = match paths {
        [first, rest @ ..] if first == "--try" => (true, rest),
        _ => (false, paths),
    };
    if paths.is_empty() || !paths.len().is_multiple_of(2) {
        return Err("columen-loads-report [--try] COLUMEN LAMINAR [COLUMEN LAMINAR ...]".into());
    }
    let mut pairs = Vec::new();
    for (n, pair) in paths.as_chunks::<2>().0.iter().enumerate() {
        let [here, there] = pair;
        let pair = (side(here, all)?, side(there, all)?);
        println!("pair {}: Columen\n{}", n + 1, table(&pair.0));
        println!("pair {}: Laminar\n{}", n + 1, table(&pair.1));
        pairs.push(pair);
    }
    println!("all of Columen\n{}", together(pairs.iter().map(|p| &p.0)));
    println!("all of Laminar\n{}", together(pairs.iter().map(|p| &p.1)));
    let decided = Decided::of(&pairs);
    let say = |what: &str, so: Option<bool>| {
        let so = so.map_or("not known", |so| if so { "yes" } else { "no" });
        println!("{what}: {so}");
    };
    say("every declared period in time here", decided.promise);
    say(
        "undeclared ones missed on both sides",
        decided.promise_shown,
    );
    for (name, so) in SLICES.iter().zip(decided.keys) {
        say(&format!("clearly later here, {name}"), so);
    }
    say("the shortest slice costs too much", decided.dear);
    say("clearly farther from the weights here", decided.weights);
    say("the bad picker is found", decided.bad_found);
    say("Laminar clearly better free than held", decided.moving);
    say("ask for a picker in the kernel", decided.picker());
    Ok(())
}

fn main() -> ExitCode {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    match report(&paths) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[path = "report/tests.rs"]
mod tests;
