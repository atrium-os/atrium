//! The loads that Columen's scheduling is compared with Laminar's by
//! (docs/spec/columen-scheduler.md §17), each run once: the cells are
//! started, told when to begin, heard, and ended. Run in place of the
//! tour by a root task that is built for it; nothing here is right or
//! wrong. What is said is for `columen-loads-report`.

use crate::loader::Loader;
use crate::scheduler::Scheduler;
use crate::tour::{Noted, PROBE_FILE, PROBE_FILE_NAMED};
use crate::{Event, Root};
use columen_abi::{Rights, SlotAddr, FOREVER};
use columen_loader::client::New;
use columen_loads::{
    calls, Kind, Load, Span, AUDIO, AUDIO_BUDGET, AUDIO_PERIOD, IDLE, KEY, TURNS, WEIGHTS,
};
use columen_rt::arch::own::counter;
use columen_rt::cap::{Cap, Endpoint, Sched};
use columen_rt::ipc::{Incoming, Message};
use columen_rt::log::Line;
use columen_rt::record::Given;
use columen_rt::{Error, Gate};
use columen_scheduler::Class;

/// The badge of a load's thread nought.
const FIRST: u64 = 100;
/// How long the threads have between the last of them being there and
/// the start, in microseconds.
const BEFORE: u64 = 100_000;
/// The slice of the stall probe, in microseconds: longer than any the
/// scheduler gives.
const PROBES: u64 = 1_000_000;
/// How long nothing may be heard, in nanoseconds: longer than a load.
const SILENCE: u64 = 600_000_000_000;
/// For how long each load runs instead of its own time, in
/// milliseconds: for the software machine, whose numbers say nothing.
const MILLIS: Option<&str> = option_env!("COLUMEN_LOADS_MILLIS");

/// How a load runs here.
struct Way {
    /// How the report is told of it.
    name: &'static str,
    load: Load,
    /// Whether the audio thread has a promise.
    declared: bool,
    /// The slice of a thread of weight 1, in microseconds.
    slice: u64,
    /// The slice is not the scheduler's to give: the root task puts it
    /// into the time behind its back.
    forced: bool,
    /// The keys' threads are a level above the busy ones, on a budget
    /// of [`KEYS`]. The scheduler has no such class yet, so this too is
    /// the root task's.
    above: bool,
}

/// The budget and the period of a key's thread that is above the busy
/// ones, in microseconds: a tenth of its core at most.
const KEYS: (u64, u64) = (1_000, 10_000);
/// Its level: the one between the shared threads and the servers.
const ABOVE: u8 = 3;

const fn way(name: &'static str, load: Load, slice: u64) -> Way {
    Way {
        name,
        load,
        declared: true,
        slice,
        forced: false,
        above: false,
    }
}

const WAYS: [Way; 10] = [
    way("audio", AUDIO, 4_000),
    // The control: it has to miss.
    Way {
        declared: false,
        ..way("audio-undeclared", AUDIO, 4_000)
    },
    way("key-4ms", KEY, 4_000),
    way("key-2ms", KEY, 2_000),
    way("key-1ms", KEY, 1_000),
    // With the longest slice, so that nothing else can be what helps.
    Way {
        above: true,
        ..way("key-above", KEY, 4_000)
    },
    // The control: the rules have to find these slices.
    Way {
        forced: true,
        ..way("key-bad", KEY, 100_000)
    },
    way("weights", WEIGHTS, 1_000),
    way("turns", TURNS, 1_000),
    way("idle", IDLE, 4_000),
];

const NEW: New = New {
    limit: 2,
    slot_bits: 5,
    stack_bits: 14,
    account: false,
};

/// Slots and an endpoint nobody serves.
struct Bench {
    loader: Loader,
    scheduler: Scheduler,
    time: SlotAddr,
    parent: (u32, SlotAddr),
    nobody: Cap<Endpoint>,
    rate: u64,
}

/// Run them, one after the other.
///
/// # Errors
/// What went wrong, and what was not run.
pub fn run<G: Gate>(root: &mut Root<'_, Noted<G>>) -> Result<(), Error> {
    let k = root.k;
    let memory = root.start_memory_manager()?;
    let loader = root.start_loader(&memory)?;
    let scheduler = root.start_scheduler()?;
    let rate = root.clock.and_then(|c| c.rate());
    let (_, time) = root.slots.take().ok_or(Error::NoSlot)?;
    let bench = Bench {
        loader,
        scheduler,
        time,
        parent: root.slots.take().ok_or(Error::NoSlot)?,
        nobody: root.memory.make(&k, &mut root.slots, 0)?,
        rate: rate.ok_or(Error::BadAnswer(1))?.hz,
    };
    for mut way in WAYS {
        if let Some(millis) = MILLIS {
            way.load.millis = millis.parse().map_err(|_| Error::BadAnswer(2))?;
        }
        Line::new()
            .text("run ")
            .text(way.name)
            .hex(bench.rate)
            .hex(way.load.millis)
            .say(k.gate);
        let begun = begin(root, &bench, &way);
        let heard = begun.and_then(|()| hear(root, &bench, &way.load));
        // Whether it went well or not, the next has the cores alone.
        let ended = end(root, &bench, &way.load);
        heard?;
        ended?;
        Line::new().text("ran ").text(way.name).say(k.gate);
    }
    Line::new().text("loads done").say(k.gate);
    Ok(())
}

/// The deadline of a call to a server.
fn soon<G: Gate>(root: &Root<'_, G>, nanoseconds: u64) -> u64 {
    let at = root.clock.and_then(|c| c.after(counter(), nanoseconds));
    at.unwrap_or(FOREVER)
}

fn threads(load: &Load) -> impl Iterator<Item = (u64, columen_loads::Thread)> + '_ {
    (0u64..).zip(load.threads.iter().copied())
}

/// Start a load's cells, each on time of its own.
fn begin<G: Gate>(root: &Root<'_, Noted<G>>, bench: &Bench, way: &Way) -> Result<(), Error> {
    let k = root.k;
    let until = || soon(root, 2_000_000_000);
    let asker = bench.loader.asker;
    let span = Span {
        rate: bench.rate,
        start: 0,
        end: 0,
    };
    for (n, thread) in threads(&way.load) {
        Line::new()
            .text("w")
            .hex(n)
            .hex(u64::from(thread.weight))
            .say(k.gate);
        let cell = FIRST.saturating_add(n);
        let audio = thread.kind == Kind::Audio && way.declared;
        // The probe is alone on its core and looks for what others take
        // from it: the end of a slice of its own is to come seldom.
        let probe = thread.kind == Kind::Stall;
        let slice = if probe { PROBES } else { way.slice };
        let forced = way.forced || probe;
        let slice = span.counts(slice.saturating_mul(u64::from(thread.weight)));
        let (class, words) = if audio {
            let words = columen_scheduler::words(span.rate, (AUDIO_BUDGET, AUDIO_PERIOD));
            (Class::Deadline, words)
        } else if forced {
            let some = span.counts(1_000);
            (Class::Shared, (some, some))
        } else {
            (Class::Shared, (slice, slice))
        };
        let given = bench.scheduler.way.time(
            &k,
            (cell, class),
            words,
            Some(thread.core),
            bench.time,
            until(),
        );
        given.map_err(|_| Error::BadAnswer(3))?;
        let time: Cap<Sched> = Cap::at(bench.time);
        if forced {
            let bench = &bench.scheduler;
            bench.configure(&k, time, (slice, slice), thread.core)?;
        }
        if way.above && thread.kind == Kind::Key {
            let words = (span.counts(KEYS.0), span.counts(KEYS.1));
            bench.scheduler.configure(&k, time, words, thread.core)?;
            bench.scheduler.raise(&k, time, ABOVE)?;
        }

        let (at, parent) = bench.parent;
        let ask = Rights::WRITE.union(Rights::GRANT);
        let endpoint = root.endpoint.slot();
        root.own.root.mint(&k, endpoint, at, ask, cell)?;
        let started = asker
            .begin(&k, cell, &PROBE_FILE_NAMED, &NEW, until())
            .and_then(|_| asker.file(&k, cell, PROBE_FILE, until))
            .and_then(|()| {
                let nobody = (bench.nobody.slot(), Rights::WRITE);
                asker.give(&k, cell, (Given::Service, 1), nobody, until())
            })
            .and_then(|()| asker.start(&k, cell, (time, false), Cap::at(parent), until));
        // The loader has both now.
        root.own.root.delete(&k, bench.time.index())?;
        root.own.root.delete(&k, at)?;
        started.map_err(|_| Error::BadAnswer(4))?;
    }
    Ok(())
}

/// Tell each when all begin, and say what they noted.
fn hear<G: Gate>(root: &mut Root<'_, Noted<G>>, bench: &Bench, load: &Load) -> Result<(), Error> {
    let k = root.k;
    let (mut here, mut over) = (0u64, 0u64);
    let all = threads(load).fold(0u64, |all, (n, _)| all | 1 << n);
    let mut span = None;
    let mut told: [u64; 5];
    let mut answer = None;
    // The last of them waits for an answer when it is ended, which is
    // as good as one.
    while over != all {
        let deadline = soon(root, SILENCE);
        let heard: Incoming = match root.next(answer.as_ref(), deadline)? {
            Event::Called(message) => message,
            Event::Stopped(r) | Event::NotStopped(r, _) | Event::Stranger(r) => {
                return Err(Error::BadAnswer(r.badge));
            }
        };
        let number = heard.badge.wrapping_sub(FIRST);
        let mut threads = threads(load);
        let Some((_, thread)) = threads.find(|(n, _)| *n == number) else {
            return Err(Error::BadAnswer(heard.badge));
        };
        answer = Some(match heard.label {
            calls::HERE => {
                here |= 1 << number;
                if here == all {
                    let mut one = Span {
                        rate: bench.rate,
                        start: 0,
                        end: 0,
                    };
                    one.start = counter().saturating_add(one.counts(BEFORE));
                    let long = one.counts(load.millis.saturating_mul(1000));
                    one.end = one.start.saturating_add(long);
                    let Span { rate, start, end } = *span.get_or_insert(one);
                    told = [rate, start, end, thread.kind.raw(), number];
                    Message {
                        label: calls::GO,
                        words: &told,
                        caps: &[],
                    }
                } else {
                    Message::empty(calls::NOT_YET)
                }
            }
            calls::NOTES => {
                for n in (0..usize::from(heard.words)).step_by(2) {
                    let at = heard.word(&k, n).unwrap_or(0);
                    let length = heard.word(&k, n.saturating_add(1)).unwrap_or(0);
                    let line = Line::new().text("s").hex(number);
                    line.hex(at).hex(length).say(k.gate);
                }
                Message::empty(0)
            }
            calls::OVER => {
                let [off, lost, short, ..] = heard.first;
                let line = Line::new().text("t").hex(number);
                line.hex(off).hex(lost).hex(short).say(k.gate);
                over |= 1 << number;
                Message::empty(0)
            }
            _ => return Err(Error::BadAnswer(heard.badge)),
        });
    }
    Ok(())
}

/// End a load's cells, and their time.
fn end<G: Gate>(root: &Root<'_, Noted<G>>, bench: &Bench, load: &Load) -> Result<(), Error> {
    let k = root.k;
    let until = || soon(root, 2_000_000_000);
    let mut went = Ok(());
    for (n, _) in threads(load) {
        let cell = FIRST.saturating_add(n);
        if bench.loader.asker.end(&k, cell, until).is_err() {
            went = Err(Error::BadAnswer(5));
        }
        // One that was never given is none of these.
        if bench.scheduler.way.end(&k, cell, until).is_err() {
            went = Err(Error::BadAnswer(6));
        }
    }
    went
}
