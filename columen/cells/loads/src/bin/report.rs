//! What the notes of the loads come to, on both sides, and what is
//! decided from it by the rules that were written before there were
//! any (docs/spec/columen-scheduler.md §17).
//!
//! `columen-loads-report COLUMEN LAMINAR [COLUMEN LAMINAR ...]`: what
//! each boot printed, in pairs. With `--try` first it decides although
//! the two guests are not alike: for the software machine.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    reason = "a program for a person at a terminal: numbers of at most some hours in counts, made into fractions"
)]

#[cfg(target_os = "none")]
compile_error!("the report is a program for the host: build the cell with --bin columen-loads");

use columen_loads::{Kind, Load, Span, AUDIO_PERIOD, KEY_WORK, LOADS, WEIGHTS, WINDOW};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::process::ExitCode;

/// The parts of the notes that the host touched may be so far apart
/// on the two sides.
const TOUCHED: f64 = 0.03;
/// What the host keeps one guest from may be so many times the other's.
const ALIKE: f64 = 2.0;
/// Less than so many microseconds of a second is as good as nothing.
const NOTHING: f64 = 100.0;
/// And so are fewer short steps in a second of a core.
const FEW: f64 = 10.0;
/// The 99th of 100 has to be so many microseconds later, and
/// [`TIMES`] as late, to be clearly worse.
const LATER: f64 = 2_000.0;
/// See [`LATER`].
const TIMES: f64 = 2.0;
/// A part so far from its weight is too far.
const FAR: f64 = 0.05;
/// The parts are judged over so many windows at once, a second: long
/// enough for a round of slices of 94 milliseconds, Laminar's own.
const ROUND: usize = 5;
/// So many of the windows may have a part that is.
const FAR_WINDOWS: f64 = 0.01;
/// What of a window or a second a stall may take, or it says nothing
/// of the weights.
const STALLED: f64 = 0.01;
/// So many of them may be left out for that, or there is no answer.
const LEFT_OUT: f64 = 0.1;
/// What of a core the switches may take with the shortest slice.
const DEAR: f64 = 0.01;

/// The names a load has with each of its slices.
const SLICES: [&str; 3] = ["key-4ms", "key-2ms", "key-1ms"];
/// And with the keys' threads a level above the busy ones.
const ABOVE: &str = "key-above";

/// What one thread noted.
#[derive(Clone, Default, Debug)]
struct Notes {
    weight: u64,
    pairs: Vec<(u64, u64)>,
    off: u64,
    short: u64,
    /// Whether it said all, and there was room for it.
    whole: bool,
}

/// One load, run once.
#[derive(Clone, Debug)]
struct Run {
    name: String,
    rate: u64,
    millis: u64,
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
                millis: hex(2)?,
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
            _ => {
                (thread.off, thread.short) = (hex(1)?, hex(3)?);
                thread.whole = hex(2)? == 0;
            }
        }
    }
    Ok(runs)
}

/// The load a run is of.
fn load(name: &str) -> Option<Load> {
    let first = name.split('-').next()?;
    LOADS.into_iter().find(|load| load.name == first)
}

/// What a run comes to.
#[derive(Clone, PartialEq, Debug, Default)]
struct Sum {
    /// The part of the notes during which the stall probe was kept from
    /// its core.
    touched: f64,
    /// Periods.
    periods: usize,
    /// Those not done in time, and the longest in microseconds: as
    /// noted, and with the stalls taken off.
    missed: Option<[(usize, f64); 2]>,
    /// How late each key was, in microseconds, in order: likewise.
    keys: [Vec<f64>; 2],
    /// The largest distance of a part from its weight, over the whole,
    /// and in what part of the seconds and of the windows it was too
    /// far. Nothing if the stalls spoiled too many of them.
    far: Option<[f64; 3]>,
    /// What part of the windows and of the seconds the stalls spoiled.
    left_out: Option<[f64; 2]>,
    /// What of the cores was nobody's of the load.
    lost: Option<f64>,
    /// How often a second a thread was put off a core, for each core.
    switches: f64,
    /// Short steps in a second of a core.
    short: f64,
    /// What a switch takes, in microseconds: the middle of them.
    switch: Option<f64>,
    /// How long the probes of an idle guest were kept from their cores,
    /// by its own kernel or the host, or, of the boot as the host saw it
    /// ([`HOST`]), its processors by the host: in microseconds of a
    /// second.
    kept_from: Option<f64>,
    /// How long the guest's processors ran in the host itself, in
    /// microseconds of a second of each, and how often they went there,
    /// if the host says it.
    outside: Option<f64>,
    exits: Option<f64>,
}

/// Of `sorted` the one that `part` of them are not beyond.
fn percentile(sorted: &[f64], part: f64) -> f64 {
    let at = (sorted.len() as f64 * part).ceil() as usize;
    sorted.get(at.saturating_sub(1)).copied().unwrap_or(0.0)
}

/// How much of `at` and the `length` after it is in these.
fn overlap(stalls: &[(u64, u64)], (at, length): (u64, u64)) -> u64 {
    let end = at + length;
    let within = stalls.iter().map(|(from, long)| {
        let to = (from + long).min(end);
        to.saturating_sub((*from).max(at))
    });
    within.sum()
}

/// From one thread's last look to the other's first after it, for each
/// time that the first was off its core: the middle of them.
fn switch(one: &Notes, other: &Notes) -> Option<u64> {
    let mut between: Vec<u64> = Vec::new();
    for (off, other) in [(one, other), (other, one)] {
        let mut back = other
            .pairs
            .iter()
            .map(|(at, length)| at + length)
            .peekable();
        for (at, length) in &off.pairs {
            while back.next_if(|back| back <= at).is_some() {}
            // Nothing if the other did not run meanwhile.
            between.extend(
                back.peek()
                    .filter(|back| **back < at + length)
                    .map(|b| b - at),
            );
        }
    }
    between.sort_unstable();
    between.get(between.len() / 2).copied()
}

/// What a run comes to.
fn sum(run: &Run) -> Result<Sum, String> {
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
    if window == 0 || run.millis == 0 {
        return Err(no("no rate or no time"));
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
    let seconds = run.millis as f64 / 1000.0;
    let on: BTreeSet<u32> = threads.iter().map(|(t, _)| t.core).collect();
    let mut sum = Sum {
        short: threads.iter().map(|(_, n)| n.short).sum::<u64>() as f64 / seconds / on.len() as f64,
        ..Sum::default()
    };

    if load.threads.iter().all(|t| t.kind == Kind::Stall) {
        let kept: u64 = threads
            .iter()
            .flat_map(|(_, n)| &n.pairs)
            .map(|p| p.1)
            .sum();
        sum.kept_from = Some(micros(kept) / seconds / on.len() as f64);
        return Ok(sum);
    }
    let mut turns = of(Kind::Turns);
    if let (Some((_, one)), Some((_, other))) = (turns.next(), turns.next()) {
        let middle = switch(one, other).ok_or_else(|| no("no turns were taken"))?;
        sum.switch = Some(micros(middle));
    }

    // Nothing of the host's is left out of the notes: what it took from
    // the probe is taken off them, beside what they were.
    let stalls: Vec<(u64, u64)> = of(Kind::Stall).flat_map(|(_, n)| n.pairs.clone()).collect();
    let mut notes = 0usize;
    let mut touched = 0usize;
    let mut both = |pair: &(u64, u64)| {
        let over = overlap(&stalls, *pair);
        notes += 1;
        touched += usize::from(over > 0);
        [pair.1, pair.1.saturating_sub(over)]
    };
    if let Some((_, notes)) = of(Kind::Audio).next() {
        let took: Vec<[u64; 2]> = notes.pairs.iter().map(&mut both).collect();
        let period = span.counts(AUDIO_PERIOD);
        sum.periods = took.len();
        sum.missed = Some([0, 1].map(|how: usize| {
            let took = || took.iter().filter_map(|t| t.get(how));
            let longest = took().max().copied().unwrap_or(0);
            (took().filter(|t| **t > period).count(), micros(longest))
        }));
    }
    let keys = of(Kind::Key).flat_map(|(_, notes)| &notes.pairs);
    let keys: Vec<[u64; 2]> = keys.map(&mut both).collect();
    sum.keys = [0, 1].map(|how: usize| {
        let mut late: Vec<f64> = keys
            .iter()
            .filter_map(|k| k.get(how))
            .map(|k| micros(*k))
            .collect();
        late.sort_unstable_by(f64::total_cmp);
        late
    });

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
    let mut cores: BTreeMap<u32, Vec<&Notes>> = BTreeMap::new();
    for (thread, notes) in of(Kind::Busy) {
        cores.entry(thread.core).or_default().push(notes);
    }
    if load.name == WEIGHTS.name {
        // Of these windows, what each of a core's threads ran.
        let ran = |notes: &Notes, windows: &[usize]| -> f64 {
            let ran = windows.iter().filter_map(|n| notes.pairs.get(*n));
            ran.map(|p| p.1).sum::<u64>() as f64
        };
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
        // The pieces of so many windows, but for a shorter one last, that
        // no stall spoiled; and what part of them were.
        let pieces = |long: usize| {
            let all = (0..count / long).map(|n| (n * long..(n + 1) * long).collect());
            let all: Vec<Vec<usize>> = all.collect();
            let of = all.len().max(1) as f64;
            let length = long as u64 * window;
            let whole = |piece: &Vec<usize>| {
                let at = begins(piece.first().copied().unwrap_or(0));
                overlap(&stalls, (at, length)) as f64 <= STALLED * length as f64
            };
            let left: Vec<Vec<usize>> = all.into_iter().filter(whole).collect();
            let out = 1.0 - left.len() as f64 / of;
            (left, out)
        };
        let too_far = |pieces: &[Vec<usize>]| {
            let far = pieces.iter().filter(|piece| furthest(piece) > FAR).count();
            far as f64 / pieces.len().max(1) as f64
        };
        let ((seconds, out), (windows, windows_out)) = (pieces(ROUND), pieces(1));
        sum.left_out = Some([windows_out, out]);
        if out.max(windows_out) <= LEFT_OUT {
            let whole = furthest(&windows.concat());
            sum.far = Some([whole, too_far(&seconds), too_far(&windows)]);
        }
        (0..count).for_each(|n| {
            both(&(begins(n), window));
        });
    }
    sum.touched = touched as f64 / notes.max(1) as f64;
    if count > 0 {
        let busy: u64 = of(Kind::Busy)
            .flat_map(|(_, n)| &n.pairs)
            .map(|p| p.1)
            .sum();
        // The others' work is not noted by the window but known. An
        // audio thread that is behind does some of it after the end.
        let end = begins(count);
        let done = of(Kind::Audio).flat_map(|(_, notes)| &notes.pairs);
        let done = done.filter(|(at, length)| at + length <= end).count();
        let known = keys.len() as f64 * span.counts(KEY_WORK) as f64
            + done as f64 * span.counts(columen_loads::AUDIO_WORK) as f64;
        let time = cores.len() as f64 * end as f64;
        sum.lost = Some(1.0 - (busy as f64 + known) / time);
        let off: u64 = threads
            .iter()
            .filter(|(t, _)| t.kind != Kind::Stall)
            .map(|(_, n)| n.off)
            .sum();
        sum.switches = off as f64 / seconds / cores.len() as f64;
    }
    Ok(sum)
}

/// A key is clearly later on the first side, the host's stalls taken
/// off.
fn later(one: &Sum, other: &Sum) -> bool {
    let [one, other] = [one, other].map(|sum| percentile(&sum.keys[1], 0.99));
    one > other * TIMES && one > other + LATER
}

/// Parts are too far from their weights, over the whole or over a
/// second. Over a window they can be for the length of a slice alone,
/// which is said and not judged.
fn far(sum: &Sum) -> bool {
    sum.far
        .is_some_and(|[whole, seconds, _]| whole > FAR || seconds > FAR_WINDOWS)
}

/// And on the first side alone; nothing if either cannot be said.
fn farther(one: &Sum, other: &Sum) -> Option<bool> {
    one.far.and(other.far)?;
    Some(far(one) && !far(other))
}

/// Neither is more than so many times the other, or both are nothing.
fn close(one: f64, other: f64, nothing: f64) -> bool {
    one.max(other) <= nothing || one.max(other) <= ALIKE * one.min(other)
}

/// Two runs were touched by the host alike.
fn touched_alike(one: &Sum, other: &Sum) -> bool {
    (one.touched - other.touched).abs() <= TOUCHED
}

/// The name, among a boot's runs, of what the host says of it: a line
/// `host` with how long its processors waited for a core of the host's,
/// how long they ran in the host and how often they went there. For
/// what it could not see it has a `-`.
const HOST: &str = "host";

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
    /// The host kept both guests' processors from their cores alike, and
    /// its stalls touched the delays that are held against each other
    /// alike. If not, nothing is decided.
    alike: Option<bool>,
    /// The idle guests had as many short steps. If not it is to be
    /// said why: one kernel's own tick is a part of what is compared.
    ticks_alike: Option<bool>,
    /// Every period was in time here, and without a promise some were
    /// not, on either side.
    promise: Option<bool>,
    promise_shown: Option<bool>,
    /// With each of the slices, from the longest: a key is later here.
    keys: [Option<bool>; 3],
    /// A key a level above the busy threads is later here in all of the
    /// pairs, and in none.
    above: Option<bool>,
    level_does: Option<bool>,
    /// The shortest slice costs too much.
    dear: Option<bool>,
    /// The parts are farther from the weights here.
    weights: Option<bool>,
    /// The rules find the slices that are bad on purpose, here and
    /// there.
    bad_found: [Option<bool>; 2],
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
        let missed = |side: &Side, name: &str| Some(side.get(name)?.missed?[1].0);
        let [long, middle, short] = SLICES;
        let keys_move = each(pairs, |(_, there)| {
            Some(later(there.get("key")?, there.get("key-free")?))
        });
        let parts_move = each(pairs, |(_, there)| {
            farther(there.get("weights")?, there.get("weights-free")?)
        });
        let alike = each(pairs, |(here, there)| {
            let host = [here, there].map(|side| side.get(HOST).and_then(|sum| sum.kept_from));
            let [one, other] = host;
            let mut alike = close(one?, other?, NOTHING);
            let mut held = vec![("audio", "audio")];
            held.extend(SLICES.map(|name| (name, "key")));
            held.push((ABOVE, "key"));
            for (one, other) in held {
                alike &= touched_alike(here.get(one)?, there.get(other)?);
            }
            Some(alike)
        });
        Decided {
            alike,
            ticks_alike: each(pairs, |(here, there)| {
                Some(close(
                    here.get("idle")?.short,
                    there.get("idle")?.short,
                    FEW,
                ))
            }),
            promise: each(pairs, |(here, _)| Some(missed(here, "audio")? == 0)),
            promise_shown: each(pairs, |(here, there)| {
                let name = "audio-undeclared";
                Some(missed(here, name)? > 0 && missed(there, name)? > 0)
            }),
            keys: [held(long), held(middle), held(short)],
            above: held(ABOVE),
            level_does: each(pairs, |(here, there)| {
                Some(!later(here.get(ABOVE)?, there.get("key")?))
            }),
            dear: each(pairs, |(here, _)| {
                let switch = here.get("turns")?.switch?;
                Some(here.get(short)?.switches * switch / 1e6 > DEAR)
            }),
            weights: each(pairs, |(here, there)| {
                farther(here.get("weights")?, there.get("weights")?)
            }),
            bad_found: [
                held("key-bad"),
                each(pairs, |(_, there)| {
                    Some(later(there.get("key-bad")?, there.get("key")?))
                }),
            ],
            moving: keys_move.zip(parts_move).map(|(keys, parts)| keys || parts),
        }
    }

    /// Whether a picker is to be asked for in the kernel; nothing if it
    /// cannot be said.
    fn picker(&self) -> Option<bool> {
        // Rules that have not been shown to fire decide nothing, and
        // neither do two guests that are not alike.
        for needed in self.bad_found.into_iter().chain([self.alike]) {
            needed.filter(|so| *so)?;
        }
        let [long, middle, short] = self.keys;
        // The shortest slice helps only if it can be paid.
        let late = long? && middle? && (short? || self.dear?);
        if self.weights? {
            return Some(true);
        }
        // What a level does already needs no picker, and what it does
        // only sometimes is not decided.
        if late && !self.level_does? {
            return self.above.filter(|so| *so);
        }
        Some(false)
    }
}

/// The middle of the keys, the 99th of 100 and the last.
fn late(keys: &[f64]) -> String {
    let [middle, most, last] = [0.5, 0.99, 1.0].map(|part| percentile(keys, part));
    format!("middle {middle:.0} us, 99th {most:.0}, longest {last:.0}")
}

/// A side's numbers, a line for each run and what it comes to below.
fn table(side: &Side) -> String {
    let mut text = String::new();
    let mut say = |line: String| {
        let _ = writeln!(text, "{line}");
    };
    for (name, sum) in side {
        say(format!(
            "  {name:<17} {:.0} short steps a second of a core, {:.1} of 100 notes touched by the host",
            sum.short,
            sum.touched * 100.0
        ));
        if let Some(lost) = sum.lost {
            say(format!(
                "    {:.0} switches a second of a core, {:.2} of 100 nobody's",
                sum.switches,
                lost * 100.0
            ));
        }
        if let Some([noted, without]) = sum.missed {
            say(format!(
                "    {} of {} periods missed, longest {:.0} us; without the stalls {}, {:.0}",
                noted.0, sum.periods, noted.1, without.0, without.1
            ));
        }
        let [noted, without] = &sum.keys;
        if !noted.is_empty() {
            let (noted, without) = (late(noted), late(without));
            say(format!(
                "    {} keys, {noted}; without the stalls {without}",
                sum.keys[0].len()
            ));
        }
        if let Some(far) = sum.far {
            let [whole, seconds, windows] = far.map(|part| part * 100.0);
            say(format!(
                "    {whole:.1} of 100 from the weights at most, too far in {seconds:.1} of 100 seconds and {windows:.1} of 100 windows"
            ));
        }
        if let Some([windows, seconds]) = sum.left_out.map(|out| out.map(|part| part * 100.0)) {
            say(format!(
                "    left out for a stall: {windows:.1} of 100 windows and {seconds:.1} of 100 seconds"
            ));
        }
        if let Some(switch) = sum.switch {
            say(format!("    a switch takes {switch:.2} us"));
        }
        if let Some(kept) = sum.kept_from {
            say(format!(
                "    kept from its core for {kept:.0} us of a second"
            ));
        }
        if name == HOST {
            let [outside, exits] = [sum.outside, sum.exits]
                .map(|so| so.map_or("not known".to_owned(), |so| format!("{so:.0}")));
            say(format!(
                "    in the host for {outside} us of a second, exits a second: {exits}"
            ));
        }
    }
    text
}

/// The same for the keys of all the boots together, without the stalls.
fn together<'a>(sides: impl Iterator<Item = &'a Side>) -> String {
    let mut keys: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for (name, sum) in sides.flatten() {
        keys.entry(name).or_default().extend(&sum.keys[1]);
    }
    let mut text = String::new();
    for (name, mut all) in keys.into_iter().filter(|(_, all)| !all.is_empty()) {
        all.sort_unstable_by(f64::total_cmp);
        let _ = writeln!(text, "  {name:<17} {} keys, {}", all.len(), late(&all));
    }
    text
}

fn side(path: &str) -> Result<Side, String> {
    let text = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let runs = runs(&String::from_utf8_lossy(&text)).map_err(|e| format!("{path}: {e}"))?;
    let mut side = Side::new();
    let host = String::from_utf8_lossy(&text);
    let host = host.lines().filter_map(|line| line.strip_prefix("host "));
    for line in host {
        let words = line.split(' ').map(|word| match word {
            "-" => Ok(None),
            word => word.parse::<f64>().map(Some),
        });
        let words: Result<Vec<_>, _> = words.collect();
        let bad = || format!("{path}: host {line}");
        let [kept_from, outside, exits] =
            words.map_err(|_| bad())?.try_into().map_err(|_| bad())?;
        let sum = Sum {
            kept_from,
            outside,
            exits,
            ..Sum::default()
        };
        side.insert(HOST.to_owned(), sum);
    }
    for run in &runs {
        let sum = sum(run).map_err(|e| format!("{path}: {e}"))?;
        if side.insert(run.name.clone(), sum).is_some() {
            return Err(format!("{path}: {} is there twice", run.name));
        }
    }
    Ok(side)
}

fn report(paths: &[String]) -> Result<(), String> {
    let (trying, paths) = match paths {
        [first, rest @ ..] if first == "--try" => (true, rest),
        _ => (false, paths),
    };
    if paths.is_empty() || !paths.len().is_multiple_of(2) {
        return Err("columen-loads-report [--try] COLUMEN LAMINAR [COLUMEN LAMINAR ...]".into());
    }
    let mut pairs = Vec::new();
    for (n, pair) in paths.as_chunks::<2>().0.iter().enumerate() {
        let [here, there] = pair;
        let pair = (side(here)?, side(there)?);
        println!("pair {}: Columen\n{}", n + 1, table(&pair.0));
        println!("pair {}: Laminar\n{}", n + 1, table(&pair.1));
        pairs.push(pair);
    }
    println!("all of Columen\n{}", together(pairs.iter().map(|p| &p.0)));
    println!("all of Laminar\n{}", together(pairs.iter().map(|p| &p.1)));
    let mut decided = Decided::of(&pairs);
    let say = |what: &str, so: Option<bool>| {
        let so = so.map_or("not known", |so| if so { "yes" } else { "no" });
        println!("{what}: {so}");
    };
    say("the host treated the two guests alike", decided.alike);
    say("as many short steps on both when idle", decided.ticks_alike);
    if trying {
        println!("(a try: the rest as if they were)");
        decided.alike = Some(true);
    }
    say("every declared period in time here", decided.promise);
    say(
        "undeclared ones missed on both sides",
        decided.promise_shown,
    );
    for (name, so) in SLICES.iter().zip(decided.keys) {
        say(&format!("clearly later here, {name}"), so);
    }
    say("a level above: clearly later here", decided.above);
    say("a level above: as good in each pair", decided.level_does);
    say("the shortest slice costs too much", decided.dear);
    say("clearly farther from the weights here", decided.weights);
    for (side, so) in ["here", "on Laminar"].iter().zip(decided.bad_found) {
        say(&format!("the bad slices are found {side}"), so);
    }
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
