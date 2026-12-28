//! What Columen's scheduling and Laminar's are compared with
//! (docs/spec/columen-scheduler.md §17): the loads, what each of their
//! threads does, and what it notes. The same code runs in a cell and
//! in a FreeBSD process; what is made of the notes is the report's
//! (`src/bin/report.rs`).
#![no_std]

/// What the threads run on.
pub trait Machine {
    /// The time counter.
    fn now(&self) -> u64;
    /// Wait without running until the counter reaches `until`.
    fn sleep(&self, until: u64);
}

/// What a thread does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Work of [`AUDIO_WORK`] in every period of [`AUDIO_PERIOD`]. It
    /// notes each release and how long after it the work was done.
    Audio,
    /// It sleeps for a while, always another, and works for
    /// [`KEY_WORK`]. It notes when it was to wake and how long after
    /// that it ran.
    Key,
    /// It always has work. It notes for each window how long it ran.
    Busy,
    /// Alone on a core, it notes each step longer than [`STALL`].
    Stall,
    /// It always has work, and notes each time it was off its core:
    /// from its last look at the counter before to its first after.
    Turns,
}

impl Kind {
    const ALL: [Kind; 5] = [Kind::Audio, Kind::Key, Kind::Busy, Kind::Stall, Kind::Turns];

    /// As a word of a message.
    #[must_use]
    pub const fn raw(self) -> u64 {
        match self {
            Kind::Audio => 1,
            Kind::Key => 2,
            Kind::Busy => 3,
            Kind::Stall => 4,
            Kind::Turns => 5,
        }
    }

    /// From one.
    #[must_use]
    pub fn from_raw(raw: u64) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| kind.raw() == raw)
    }
}

/// One thread of a load.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Thread {
    /// What it does.
    pub kind: Kind,
    /// Where it is put.
    pub core: u32,
    /// Its weight among the busy ones.
    pub weight: u32,
}

const fn thread(kind: Kind, core: u32, weight: u32) -> Thread {
    Thread { kind, core, weight }
}

/// The core of the stall probe, which no load uses.
pub const SPARE: u32 = 3;

/// Work of microseconds, in every so many.
pub const AUDIO_WORK: u64 = 500;
/// See [`AUDIO_WORK`]: 128 frames at 48 kHz are 2.67 milliseconds.
pub const AUDIO_PERIOD: u64 = 2700;
/// The budget the audio thread asks for in that period.
pub const AUDIO_BUDGET: u64 = 800;
/// What follows a key, in microseconds.
pub const KEY_WORK: u64 = 200;
/// The shortest and the longest time between two keys, in
/// microseconds.
pub const KEY_SLEEP: (u64, u64) = (7_000, 23_000);
/// What the notes are judged in, in microseconds.
pub const WINDOW: u64 = 200_000;
/// A step of the stall probe that is noted, in microseconds.
pub const STALL: u64 = 50;
/// A step from one look at the counter to the next that is longer, in
/// microseconds, is somebody else's.
const MINE: u64 = 20;
/// One that is longer than this and not that long is counted: an
/// interrupt, most likely.
const SHORT: u64 = 5;

/// A set of threads that run for a while.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Load {
    /// How the notes name it.
    pub name: &'static str,
    /// Its threads, by their numbers.
    pub threads: &'static [Thread],
    /// How long it runs, in milliseconds.
    pub millis: u64,
}

/// One audio thread beside twice as many busy ones as there are cores.
pub const AUDIO: Load = Load {
    name: "audio",
    threads: &[
        thread(Kind::Audio, 0, 1),
        thread(Kind::Busy, 0, 1),
        thread(Kind::Busy, 0, 1),
        thread(Kind::Busy, 1, 1),
        thread(Kind::Busy, 1, 1),
        thread(Kind::Busy, 2, 1),
        thread(Kind::Busy, 2, 1),
        thread(Kind::Stall, SPARE, 1),
    ],
    millis: 27_000,
};

/// On each core one that waits for a key, beside two busy ones.
pub const KEY: Load = Load {
    name: "key",
    threads: &[
        thread(Kind::Key, 0, 1),
        thread(Kind::Busy, 0, 1),
        thread(Kind::Busy, 0, 1),
        thread(Kind::Key, 1, 1),
        thread(Kind::Busy, 1, 1),
        thread(Kind::Busy, 1, 1),
        thread(Kind::Key, 2, 1),
        thread(Kind::Busy, 2, 1),
        thread(Kind::Busy, 2, 1),
        thread(Kind::Stall, SPARE, 1),
    ],
    millis: 32_000,
};

/// On each core busy threads of weights 1, 2 and 4.
pub const WEIGHTS: Load = Load {
    name: "weights",
    threads: &[
        thread(Kind::Busy, 0, 1),
        thread(Kind::Busy, 0, 2),
        thread(Kind::Busy, 0, 4),
        thread(Kind::Busy, 1, 1),
        thread(Kind::Busy, 1, 2),
        thread(Kind::Busy, 1, 4),
        thread(Kind::Busy, 2, 1),
        thread(Kind::Busy, 2, 2),
        thread(Kind::Busy, 2, 4),
        thread(Kind::Stall, SPARE, 1),
    ],
    millis: 20_000,
};

/// Two that take turns on one core: what a switch costs.
pub const TURNS: Load = Load {
    name: "turns",
    threads: &[
        thread(Kind::Turns, 0, 1),
        thread(Kind::Turns, 0, 1),
        thread(Kind::Stall, SPARE, 1),
    ],
    millis: 8_000,
};

/// Nothing but a probe on each core: what the guest and its host take
/// by themselves.
pub const IDLE: Load = Load {
    name: "idle",
    threads: &[
        thread(Kind::Stall, 0, 1),
        thread(Kind::Stall, 1, 1),
        thread(Kind::Stall, 2, 1),
        thread(Kind::Stall, SPARE, 1),
    ],
    millis: 60_000,
};

/// The loads, by their numbers.
pub const LOADS: [Load; 5] = [AUDIO, KEY, WEIGHTS, TURNS, IDLE];

/// When a load runs, on a counter of so many counts a second.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Span {
    /// Counts of the time counter in a second.
    pub rate: u64,
    /// When all of its threads begin.
    pub start: u64,
    /// When they end.
    pub end: u64,
}

impl Span {
    /// So many microseconds in counts.
    #[must_use]
    pub fn counts(&self, micros: u64) -> u64 {
        let counts = u128::from(self.rate).saturating_mul(u128::from(micros)) / 1_000_000;
        u64::try_from(counts).unwrap_or(u64::MAX)
    }
}

/// What a cell of these says to whoever started it, and hears. Every
/// message is a call.
pub mod calls {
    /// It is there. The answer is [`NOT_YET`] or [`GO`].
    pub const HERE: u16 = 1;
    /// Some of its notes: the moment and the length of each.
    pub const NOTES: u16 = 2;
    /// It has said all: how often it was off its core while it had
    /// work, how many notes there was no room for, and its short steps
    /// ([`super::Counted::short`]).
    pub const OVER: u16 = 3;
    /// Not all of them are there: ask again.
    pub const NOT_YET: u16 = 1;
    /// Go on: to [`HERE`] with the rate, the start, the end, the kind
    /// of thread ([`super::Kind::raw`]) and its number.
    pub const GO: u16 = 2;
    /// The most notes in one message.
    pub const MOST: usize = 100;
}

/// What a thread writes down: pairs of a moment since the start and a
/// length, both in counts.
pub trait Notes {
    /// One more; what there is no room for is counted by the notes.
    fn note(&mut self, at: u64, length: u64);
}

/// Notes in memory that is there from the start: writing them down
/// is to cost the same every time.
pub struct Room<'a> {
    pairs: &'a mut [(u64, u64)],
    used: usize,
    lost: u64,
}

impl<'a> Room<'a> {
    /// Notes into this memory.
    #[must_use]
    pub fn over(pairs: &'a mut [(u64, u64)]) -> Room<'a> {
        Room {
            pairs,
            used: 0,
            lost: 0,
        }
    }

    /// What was noted.
    #[must_use]
    pub fn pairs(&self) -> &[(u64, u64)] {
        self.pairs.get(..self.used).unwrap_or(&[])
    }

    /// How many there was no room for.
    #[must_use]
    pub fn lost(&self) -> u64 {
        self.lost
    }
}

impl Notes for Room<'_> {
    fn note(&mut self, at: u64, length: u64) {
        match self.pairs.get_mut(self.used) {
            Some(place) => {
                *place = (at, length);
                self.used = self.used.saturating_add(1);
            }
            None => self.lost = self.lost.saturating_add(1),
        }
    }
}

/// The most notes one thread makes: an audio thread's periods.
pub const MOST_NOTES: usize = 10_100;

/// What a thread counts besides its notes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Counted {
    /// How often it was put off its core while it had work.
    pub off: u64,
    /// How many steps were longer than a thread's own mostly are, but
    /// not long enough to be somebody else's.
    pub short: u64,
}

/// Be thread `number` of a load, from its start to its end.
pub fn run<M: Machine, N: Notes>(
    machine: &M,
    (number, thread): (u64, Thread),
    span: Span,
    notes: &mut N,
) -> Counted {
    machine.sleep(span.start);
    let mut own = Own {
        machine,
        mine: span.counts(MINE),
        short: span.counts(SHORT),
        counted: Counted::default(),
    };
    match thread.kind {
        Kind::Audio => audio(&mut own, span, notes),
        Kind::Key => key(&mut own, number, span, notes),
        Kind::Busy => busy(&mut own, span, notes),
        Kind::Stall => stall(&mut own, span, notes),
        Kind::Turns => turns(&mut own, span, notes),
    }
    own.counted
}

/// A thread's own work, told from others' by the length of a step.
struct Own<'a, M> {
    machine: &'a M,
    mine: u64,
    short: u64,
    counted: Counted,
}

impl<M: Machine> Own<'_, M> {
    /// Work so much, and say when it was done.
    fn work(&mut self, counts: u64) -> u64 {
        let (mut ran, mut last) = (0u64, self.machine.now());
        while ran < counts {
            ran = ran.saturating_add(self.step(&mut last));
        }
        last
    }

    /// One step, whoever's it was.
    fn look(&mut self, last: &mut u64) -> u64 {
        let now = self.machine.now();
        let step = now.saturating_sub(*last);
        *last = now;
        let Counted { off, short } = &mut self.counted;
        if step > self.mine {
            *off = off.saturating_add(1);
        } else if step > self.short {
            *short = short.saturating_add(1);
        }
        step
    }

    /// One step, and how much of it was this thread's.
    fn step(&mut self, last: &mut u64) -> u64 {
        let step = self.look(last);
        if step > self.mine {
            0
        } else {
            step
        }
    }
}

fn audio<M: Machine, N: Notes>(own: &mut Own<'_, M>, span: Span, notes: &mut N) {
    let period = span.counts(AUDIO_PERIOD).max(1);
    let work = span.counts(AUDIO_WORK);
    let mut release = span.start;
    // The last one is to be over by the end.
    while release.saturating_add(period) <= span.end {
        own.machine.sleep(release);
        let done = own.work(work);
        notes.note(
            release.saturating_sub(span.start),
            done.saturating_sub(release),
        );
        release = release.saturating_add(period);
    }
}

fn key<M: Machine, N: Notes>(own: &mut Own<'_, M>, number: u64, span: Span, notes: &mut N) {
    let (least, most) = KEY_SLEEP;
    let work = span.counts(KEY_WORK);
    // The same keys in every run, and others for each thread.
    let mut random = number.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    loop {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let more = (random >> 8)
            .checked_rem(most.saturating_sub(least))
            .unwrap_or(0);
        let sleep = span.counts(least.saturating_add(more));
        let wake = own.machine.now().saturating_add(sleep);
        if wake >= span.end {
            return;
        }
        own.machine.sleep(wake);
        let ran = own.machine.now();
        notes.note(wake.saturating_sub(span.start), ran.saturating_sub(wake));
        own.work(work);
    }
}

fn busy<M: Machine, N: Notes>(own: &mut Own<'_, M>, span: Span, notes: &mut N) {
    let window = span.counts(WINDOW).max(1);
    let (mut from, mut ran) = (span.start, 0u64);
    let mut last = own.machine.now();
    // The counts of the whole can be a few more than those of its
    // windows: they are no window of their own.
    let there_is = |from: u64| from.saturating_add(window) <= span.end;
    while there_is(from) {
        let step = own.step(&mut last);
        // Windows it did not run in are noted as well.
        while last >= from.saturating_add(window) && there_is(from) {
            notes.note(from.saturating_sub(span.start), ran);
            (from, ran) = (from.saturating_add(window), 0);
        }
        ran = ran.saturating_add(step);
    }
}

fn stall<M: Machine, N: Notes>(own: &mut Own<'_, M>, span: Span, notes: &mut N) {
    longer(own, span, span.counts(STALL), notes);
}

fn turns<M: Machine, N: Notes>(own: &mut Own<'_, M>, span: Span, notes: &mut N) {
    longer(own, span, own.mine, notes);
}

/// Note each step longer than `least`.
fn longer<M: Machine, N: Notes>(own: &mut Own<'_, M>, span: Span, least: u64, notes: &mut N) {
    let mut last = own.machine.now();
    while last < span.end {
        let from = last;
        let step = own.look(&mut last);
        if step > least {
            notes.note(from.saturating_sub(span.start), step);
        }
    }
}

#[cfg(test)]
mod tests;
