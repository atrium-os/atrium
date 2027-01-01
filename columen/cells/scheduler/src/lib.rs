//! Columen's scheduler, the part that decides (design:
//! `docs/spec/columen-scheduler.md`).
//!
//! The kernel holds a thread to the budget its `SchedContext` has,
//! and knows nothing of whose it is or what it is for. This keeps the
//! books: whose each context is, how much of a core is promised, and
//! how much one asker may have.
//!
//! **The books never say less than what is out.** Every context is
//! the scheduler's own, made when it starts. An asker gets a copy that
//! can be bound and lent and no more, so nobody can destroy one behind
//! its back, and `END` takes every copy.
//!
//! **What is given back is not free at once.** An asker that ended its
//! time and asked again would have a whole budget each time, and with
//! it the core. So what a time had of a core stays taken until its
//! period has gone by. What is changed counts until then as the
//! heavier of what it was and what it is: in the period that runs
//! the kernel gives no more than either budget allows.
//!
//! **A deadline that is given is a promise** ([`promise`]): a thread
//! that is ready at most once in a period, and does no more than its
//! budget, is done within the period, beside all that was given before
//! and will be given after.
//!
//! **The front** (spec §22). A [`Class::Front`] time is two contexts: a
//! small budget, and an ordinary shared one that its thread goes on
//! with. The small one is above the shared class only while its asker
//! is said to be in front, and on no core are two up in one period.
//!
//! In its root CNode the scheduler has one slot for each row of its
//! books, with the context in it.
#![no_std]

pub mod calls;
pub mod client;
pub mod promise;
#[cfg(test)]
mod promise_tests;
pub mod shares;
#[cfg(test)]
mod shares_tests;
#[cfg(test)]
mod tests;

use promise::{is_kept, Load};
use shares::{slice, turns, Share, Shares, ONE};

use calls::{ANY, ASK, CHANGE, DONE, END, FAILED, FRONT, LEAVE, LIMIT, REFUSED, STATE};
use columen_abi::{Error as Status, Rights, SlotAddr, Taking, Transfer, FOREVER};
use columen_rt::cap::{CNode, Cap, Endpoint, Kernel, Place, Reply, Sched, SchedControl};
use columen_rt::ipc::{self, Heard, Incoming, Message};
use columen_rt::memory::BUSY_TRIES;
use columen_rt::{again, Error, Gate};

/// How many parts a core has.
pub const WHOLE: u32 = 100;
/// The most parts of a core that go to deadlines, with the servers'
/// reserves and the front.
pub const MOST_DEADLINE: u32 = 75;
/// How many times there are at most, of all askers.
pub const TIMES: usize = 64;
/// How many cores there are at most.
pub const CORES: usize = 64;
/// How many deadlines there are on a core at most, with those that
/// rest: what is worked out for one more grows with it.
pub const MOST_ON_CORE: usize = 16;
/// How many cores are tried for a deadline that can be on any.
const TRIES: u32 = 3;
/// How often one call looks at one deadline for the sake of another.
const PROMISE_STEPS: u32 = 16_000;
/// The longest that the kernel can keep a thread from its core, or
/// leave it there beyond its budget, in microseconds. Under a
/// hypervisor that has nothing else to do it was 28 to 55, and up to
/// 129 on a machine with an IOMMU, which this has to hold for as well;
/// to be measured without a hypervisor (spec §16). That is 150, and 40
/// for how far ahead the kernel sets its timer at the least: 5 on a
/// processor and up to 39 on the software machine, which says it at its
/// boot. On a machine where that is more, what is said of budgets here is
/// no promise.
const LATE_MICROS: u64 = 190;
/// The levels (spec §16): the higher runs first. What is not named
/// here has nought.
pub mod levels {
    /// Of the background class.
    pub const BACKGROUND: u8 = 1;
    /// Of the shared class.
    pub const SHARED: u8 = 2;
    /// Of the small budget of whoever is in front.
    pub const FRONT: u8 = 3;
    /// Of the servers every program calls: above all programs that
    /// share, and below the deadlines, which they never keep waiting.
    pub const SERVERS: u8 = 4;
    /// Of the root task, which hears of faults.
    pub const ROOT: u8 = 5;
    /// The lowest of a deadline, for the longest period there is.
    pub const DEADLINE: u8 = 8;
    /// The highest, for the shortest.
    pub const HIGHEST: u8 = 59;
}
/// How many levels are told in one go at a change of front, which may
/// be on the scheduler's reserve (spec §22): what is left waits for
/// the next.
const MOST_LEVELS: u32 = 16;
/// How many words a request or an answer has at most.
pub const WORDS: usize = 6;
/// How many steps of a revoke one `END` makes.
const REVOKE_TRIES: u32 = 4;
/// How often a context can be taken from a thread before it is
/// nobody's: once each from the thread it is lent to, the one it is
/// bound to and the one it is a reserve of, and once to hear so.
const UNBIND_TRIES: u32 = 4;

/// What a time is for (spec §3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    /// Work that is late after its period: it gets a budget out of
    /// every period, if there is room for it.
    Deadline,
    /// Every program that says nothing: the budget is the period, a
    /// slice and then the back of the queue.
    Shared,
    /// What may be late: as shared.
    Background,
    /// Shared, and in front of the others for a moment after each wait
    /// while its asker is in front.
    Front,
    /// What a server that works on its callers' time goes on with when
    /// that is taken from it (kernel spec §6.2b): a budget out of every
    /// period, at the servers' level. For no asker: whoever starts
    /// servers asks for it without a badge.
    Reserve,
}

impl Class {
    /// All that a badge can allow.
    pub const ALL: [Class; 4] = [
        Class::Deadline,
        Class::Shared,
        Class::Background,
        Class::Front,
    ];

    /// The class with this number in a message.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Option<Class> {
        match raw {
            0 => Some(Class::Deadline),
            1 => Some(Class::Shared),
            2 => Some(Class::Background),
            3 => Some(Class::Front),
            4 => Some(Class::Reserve),
            _ => None,
        }
    }

    /// Its number in a message.
    #[must_use]
    pub const fn raw(self) -> u64 {
        match self {
            Class::Deadline => 0,
            Class::Shared => 1,
            Class::Background => 2,
            Class::Front => 3,
            Class::Reserve => 4,
        }
    }

    /// Its bit in a badge, if a badge can allow it.
    const fn bit(self) -> u8 {
        match self {
            Class::Deadline => 1,
            Class::Shared => 2,
            Class::Background => 4,
            Class::Front => 8,
            Class::Reserve => 0,
        }
    }
}

/// The bit in a badge of who says which asker is in front.
const CHOOSES: u8 = 16;

/// The first bit of the parts, of the most times and of the number in
/// a badge; how wide the first two are.
const PARTS_AT: u32 = 5;
const MOST_AT: u32 = 12;
const NUMBER_AT: u32 = 20;
const PARTS_MASK: u64 = 0x7f;
const MOST_MASK: u64 = 0xff;
/// The largest number there is for an asker. At a thousand cells a
/// second they last for more than five hundred years.
pub const LAST_NUMBER: u64 = u64::MAX >> NUMBER_AT;

/// Who asks, and what for at most. All of it is in the badge, so
/// whoever hands out the way to the scheduler decides it, and the
/// scheduler has no second list to keep.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Asker {
    /// Which one, from one to [`LAST_NUMBER`]. Two badges with the same
    /// number are two askers all the same.
    pub number: u64,
    classes: u8,
    /// Whether it says who is in front.
    chooses: bool,
    /// Whether it asked without a badge.
    whole: bool,
    /// How many times it has at most, in all classes and on all cores.
    /// One of [`Class::Front`] counts as two.
    pub most: u8,
    /// How many parts of any one core it has at most for deadlines.
    pub parts: u8,
}

/// What the signed manifest of a cell says of its time.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Manifest {
    /// Whether it may have a window, so that it can be in front.
    pub window: bool,
    /// The parts in 100 of any one core that are for its deadlines.
    pub deadlines: u8,
    /// How many times it has at most.
    pub most: u8,
}

/// The numbers for askers, each given once and never again.
#[derive(Debug)]
pub struct Numbers(u64);

impl Numbers {
    /// From `first` on.
    #[must_use]
    pub const fn after(before: u64) -> Numbers {
        Numbers(before)
    }

    /// The next one. When there is none left there never is one again,
    /// and whoever starts cells starts no more.
    pub fn give(&mut self) -> Option<u64> {
        let next = self.0.checked_add(1).filter(|n| *n <= LAST_NUMBER)?;
        self.0 = next;
        Some(next)
    }
}

impl Asker {
    /// An asker that may ask for these classes. (With a number that is
    /// too large it is nobody: number nought, whose badge is none.)
    #[must_use]
    pub fn new(number: u64, classes: &[Class], most: u8, parts: u8) -> Asker {
        Asker {
            number: if number <= LAST_NUMBER { number } else { 0 },
            classes: classes.iter().fold(0, |all, class| all | class.bit()),
            chooses: false,
            whole: false,
            most,
            parts: parts.min(100),
        }
    }

    /// Whoever calls through the endpoint itself: it has reserves, and
    /// nothing else. Its times are in the books under a badge that is
    /// none ([`Asker::from_badge`]), so nobody who comes with one is it.
    const WHOLE: Asker = Asker {
        number: 0,
        classes: 0,
        chooses: false,
        whole: true,
        most: u8::MAX,
        parts: 100,
    };

    /// The asker that a cell is by its manifest (note §24): the one
    /// place that turns what is signed into what may be asked for.
    /// Everybody may share and work in the background; only who may
    /// have a window can be in front, and only who has parts for them
    /// has deadlines. None of them says who is in front.
    #[must_use]
    pub fn of_cell(number: u64, manifest: Manifest) -> Asker {
        let Manifest {
            window,
            deadlines,
            most,
        } = manifest;
        let mut classes = Class::Shared.bit() | Class::Background.bit();
        if window {
            classes |= Class::Front.bit();
        }
        if deadlines != 0 {
            classes |= Class::Deadline.bit();
        }
        Asker {
            classes,
            ..Asker::new(number, &[], most, deadlines)
        }
    }

    /// The one who says who is in front, and has no time by it.
    #[must_use]
    pub fn chooser(number: u64) -> Asker {
        Asker {
            chooses: true,
            ..Asker::new(number, &[], 0, 0)
        }
    }

    /// The badge that says so: the classes in the bits 0 to 3, whether
    /// it says who is in front in bit 4, the parts from bit 5 on, the
    /// most from bit 12 on and the number from bit 20 on. There is
    /// no bit without a meaning.
    #[must_use]
    pub fn badge(self) -> u64 {
        let chooses = if self.chooses { CHOOSES } else { 0 };
        u64::from(self.classes | chooses)
            | u64::from(self.parts) << PARTS_AT
            | u64::from(self.most) << MOST_AT
            | self.number << NUMBER_AT
    }

    /// The asker with this badge, or none.
    #[must_use]
    pub fn from_badge(badge: u64) -> Option<Asker> {
        let [first, ..] = badge.to_le_bytes();
        let parts = u8::try_from(badge >> PARTS_AT & PARTS_MASK).ok()?;
        let most = u8::try_from(badge >> MOST_AT & MOST_MASK).ok()?;
        let number = badge >> NUMBER_AT;
        let (classes, chooses) = (first & 15, first & CHOOSES != 0);
        // Who chooses has no time by that badge.
        if number == 0 || parts > 100 || chooses && (classes, most, parts) != (0, 0, 0) {
            return None;
        }
        Some(Asker {
            number,
            classes,
            chooses,
            whole: false,
            most,
            parts,
        })
    }

    /// Whether it may ask for this class.
    #[must_use]
    pub const fn may(self, class: Class) -> bool {
        match class {
            Class::Reserve => self.whole,
            class => self.classes & class.bit() != 0,
        }
    }
}

/// The least and the most a budget or a period can be, in counts of
/// the time counter.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bounds {
    /// The least budget: below it a thread does nothing but come and
    /// go.
    pub least: u64,
    /// The longest period of a deadline.
    pub deadline: u64,
    /// The longest slice of the shared class. Everybody on the core
    /// waits for it.
    pub shared: u64,
    /// The longest slice in the background.
    pub background: u64,
    /// The small budget of a time in front, and its period.
    pub front: (u64, u64),
    /// The longest that the kernel can keep a thread from its core or
    /// leave it there beyond its budget: a hold of its lock, and the
    /// timer's lateness.
    pub late: u64,
    /// The shortest slice that a share is divided into (§25).
    pub split: u64,
    /// How often it looks at what the threads of a core had.
    pub look: u64,
    /// How long after one step of a look the next is at the earliest:
    /// the period of its reserve, which each is to fit in.
    pub between: u64,
    /// How long an asker without a time is remembered, and the longest
    /// between two looks at a core where nobody runs.
    pub keep: u64,
}

impl Bounds {
    /// The ones there are, for a time counter of so many counts a
    /// second: no period of a deadline over 100 milliseconds, slices of
    /// 4 milliseconds at most, or 2 in the background, and 190 microseconds
    /// that a thread can be late by. No budget is under
    /// twice that: what is overrun is paid back, and more than half of
    /// a budget costs its thread a period.
    #[must_use]
    pub fn of(counts_in_a_second: u64) -> Bounds {
        // What must be no more than something is rounded down, and what
        // must be no less up, as `words` does it: else a time that is just
        // at a bound is one at some rates of the counter and none at others.
        let (down, micros) = (
            |n| counts(counts_in_a_second, n).0,
            |n| counts(counts_in_a_second, n).1,
        );
        let late = down(LATE_MICROS);
        Bounds {
            least: down(LATE_MICROS.saturating_mul(2)).max(1),
            deadline: micros(100_000),
            shared: micros(4_000),
            background: micros(2_000),
            front: (micros(1_000), micros(10_000)),
            late,
            split: micros(500),
            look: micros(100_000),
            between: micros(16_000),
            keep: micros(1_600_000),
        }
    }

    /// What the kernel is told for a deadline of so much: a period
    /// that is shorter by what a release can be late, so that the next
    /// one on time finds a whole budget; and its level, from the period
    /// alone, four for each doubling of it. None if the budget does not fit in it.
    fn deadline(&self, budget: u64, period: u64) -> Option<Load> {
        let period = period.checked_sub(self.late).filter(|p| budget <= *p)?;
        let below = quarters(self.deadline).saturating_sub(quarters(period));
        let level = u32::from(levels::DEADLINE).saturating_add(below);
        let level = u8::try_from(level).unwrap_or(u8::MAX).min(levels::HIGHEST);
        Some(Load {
            budget,
            period,
            level,
        })
    }

    /// The same for a time of any class. For the front it is what its
    /// thread goes on with.
    fn load(&self, class: Class, (budget, period): (u64, u64)) -> Option<Load> {
        let level = match class {
            Class::Deadline => return self.deadline(budget, period),
            Class::Shared | Class::Front => levels::SHARED,
            Class::Background => levels::BACKGROUND,
            Class::Reserve => levels::SERVERS,
        };
        Some(Load {
            budget,
            period,
            level,
        })
    }

    /// The parts of a core that a time with these words takes from what
    /// deadlines can have, or nothing if they are none for the class.
    #[must_use]
    pub fn parts_of(&self, class: Class, (budget, period): (u64, u64)) -> Option<u32> {
        let load = self.load(class, (budget, period))?;
        self.hold(class, budget, period).then_some(match class {
            Class::Deadline | Class::Reserve => parts(load.budget, load.period),
            Class::Shared | Class::Background | Class::Front => 0,
        })
    }

    /// Whether these are words for the class.
    fn hold(&self, class: Class, budget: u64, period: u64) -> bool {
        let (longest, whole) = match class {
            Class::Deadline | Class::Reserve => (self.deadline, false),
            Class::Shared | Class::Front => (self.shared, true),
            Class::Background => (self.background, true),
        };
        budget != 0
            && budget >= self.least
            && budget <= period
            && period <= longest
            && (budget == period || !whole)
    }
}

/// A number that grows by four with each doubling of `n`, and in
/// between with the two bits after its first.
fn quarters(n: u64) -> u32 {
    let doublings = n.checked_ilog2().unwrap_or(0);
    let next = n.checked_shl(64u32.saturating_sub(doublings)).unwrap_or(0) >> 62;
    doublings
        .saturating_mul(4)
        .saturating_add(u32::try_from(next).unwrap_or(0))
}

/// So many microseconds in counts of a time counter with so many a
/// second, rounded down and rounded up.
fn counts(counts_in_a_second: u64, micros: u64) -> (u64, u64) {
    let counts = u128::from(counts_in_a_second).saturating_mul(u128::from(micros));
    let of = |counts| u64::try_from(counts).unwrap_or(u64::MAX);
    (of(counts / 1_000_000), of(counts.div_ceil(1_000_000)))
}

/// The words to ask for a time with, from its budget and its period in
/// microseconds. Whoever asks makes them with this and in no other way.
///
/// The budget is rounded down and the period up, so a time is no more of
/// a core in counts than in microseconds, and one that is within the
/// [`Bounds`] in microseconds is within them at every rate of the counter.
/// Where the two are the same, they stay so.
#[must_use]
pub fn words(counts_in_a_second: u64, (budget, period): (u64, u64)) -> (u64, u64) {
    let down = counts(counts_in_a_second, budget).0;
    if budget == period {
        return (down, down);
    }
    (down, counts(counts_in_a_second, period).1)
}

/// The parts of a core that `budget` counts of every `period` are,
/// rounded up. A period of nought is all of it and more.
#[must_use]
pub fn parts(budget: u64, period: u64) -> u32 {
    let all = u128::from(budget).saturating_mul(u128::from(WHOLE));
    let parts = all
        .checked_add(u128::from(period))
        .and_then(|n| n.checked_sub(1))
        .and_then(|n| n.checked_div(u128::from(period)));
    parts
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(u32::MAX)
}

/// How far a time is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// Nobody's.
    Free,
    /// Out.
    Live,
    /// It can only be ended.
    Ending,
    /// The context a time in front goes on with. The row of that one
    /// says how far both are.
    Second,
    /// Ended, and its context is nobody's again. What it had of the
    /// core is still taken, until `Row::until`.
    Resting,
}

/// No load at all: with another it is the other ([`Load::or`]).
const NOTHING: Load = Load {
    budget: 0,
    period: u64::MAX,
    level: 0,
};

/// One time: a row of the books, and the context that goes with it.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    stage: Stage,
    /// Whose, and the number that one gave it.
    badge: u64,
    name: u64,
    class: Class,
    core: u32,
    /// The other of the two rows of a time in front.
    other: Option<usize>,
    /// What it has of the core, if it is a deadline or a reserve.
    parts: u32,
    /// What the kernel was told.
    load: Load,
    /// What it had before it was changed, the most of each if that was
    /// more than once. It counts until `until`.
    old_parts: u32,
    old_load: Load,
    old_period: u64,
    until: u64,
    /// The slice its asker asked for, which `load` can be less than, for
    /// a context that takes turns with others and may go on: a shared
    /// time, or what a time in front goes on with. For every other row,
    /// also one whose time ends, it is nought, and such a row is never
    /// told a slice: that would give it time again.
    asked: u64,
    /// What its context had run in all when it was last looked at, if
    /// that is known, and the turns it had since the last whole look.
    ran: Option<u64>,
    turns: u64,
    /// The kernel did not take its last slice.
    unsure: bool,
}

impl Row {
    /// Nobody's.
    pub const EMPTY: Row = Row {
        stage: Stage::Free,
        badge: 0,
        name: 0,
        class: Class::Background,
        core: 0,
        other: None,
        parts: 0,
        load: NOTHING,
        old_parts: 0,
        old_load: NOTHING,
        old_period: 0,
        until: 0,
        asked: 0,
        ran: None,
        turns: 0,
        unsure: false,
    };

    /// What it takes of its core at `now`.
    fn taken(&self, now: u64) -> u32 {
        let old = if self.changed(now) { self.old_parts } else { 0 };
        self.parts.max(old)
    }

    /// What it is to the others of its core at `now`.
    fn load(&self, now: u64) -> Load {
        if self.changed(now) {
            self.load.or(self.old_load)
        } else {
            self.load
        }
    }

    /// Whether what it was before its last change still counts.
    const fn changed(&self, now: u64) -> bool {
        self.until > now
    }

    /// Whether it is this asker's with this number.
    fn is(&self, badge: u64, name: u64) -> bool {
        matches!(self.stage, Stage::Live | Stage::Ending)
            && (self.badge, self.name) == (badge, name)
    }
}

/// What the scheduler works with.
#[derive(Clone, Copy)]
pub struct Own<'a> {
    /// Its root CNode, to be read and written.
    pub root: Cap<CNode>,
    /// What puts time into a context.
    pub control: Cap<SchedControl>,
    /// Where it is asked.
    pub endpoint: Cap<Endpoint>,
    /// What holds the asker.
    pub reply: Cap<Reply>,
    /// The slot of the first row's context in the root CNode; the
    /// others follow. Each is the owner's capability, and nothing has
    /// been made from it.
    pub first: u32,
    /// For each core, the parts of it that are out already, which
    /// deadlines are not to have: the reserves of the servers there.
    /// All of them for a core that does not run.
    pub spoken: &'a [u32],
    /// For each core, the parts set aside for the front. A core with
    /// fewer than one such budget is has none.
    pub front: &'a [u32],
    /// What a budget and a period can be.
    pub bounds: Bounds,
    /// The time counter now.
    pub now: &'a dyn Fn() -> u64,
}

/// What somebody asked.
#[derive(Clone, Copy, Debug)]
pub struct Request {
    /// The badge it came with.
    pub badge: u64,
    /// The call.
    pub label: u16,
    /// How many words there were, also beyond [`WORDS`].
    pub count: usize,
    /// The words, nought where there were none.
    pub words: [u64; WORDS],
}

/// What it is told.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// One of [`calls`].
    pub label: u16,
    words: [u64; WORDS],
    count: usize,
    /// The context a copy of is to go with it, without the owner's
    /// right. Whoever does not get it can end the time and ask again.
    pub gift: Option<SlotAddr>,
}

impl Answer {
    fn new(label: u16, said: &[u64]) -> Answer {
        let mut words = [0; WORDS];
        for (to, from) in words.iter_mut().zip(said) {
            *to = *from;
        }
        Answer {
            label,
            words,
            count: said.len().min(WORDS),
            gift: None,
        }
    }

    /// Its words.
    #[must_use]
    pub fn words(&self) -> &[u64] {
        self.words.get(..self.count).unwrap_or(&[])
    }
}

/// Why something was not done.
#[derive(Clone, Copy, Debug)]
enum Why {
    Refused,
    Limit,
    Failed(Error),
}

impl From<Error> for Why {
    fn from(e: Error) -> Why {
        Why::Failed(e)
    }
}

/// Who is in front. Askers are named by their badges, and nought is
/// nobody.
#[derive(Clone, Copy, Debug)]
struct Front {
    /// Who is to be.
    wish: u64,
    /// Whose times are up, or are being put up.
    up: u64,
    /// From when on another's may be: a period after the last of those
    /// before is down, or `None` while one of them may still be up.
    from: Option<u64>,
    /// Whether some level is not known to be as it should.
    unsure: bool,
}

/// When it looks at a core next.
#[derive(Clone, Copy, Debug)]
struct Due {
    at: u64,
    /// How long after that the next is.
    wait: u64,
}

/// How far it is with a look: the core, and the next row to read or to
/// tell.
#[derive(Clone, Copy, Debug)]
enum Step {
    Read(u32, usize),
    Tell(u32, usize),
}

/// What it does by itself for the shares by app (§25).
struct Watch {
    /// The cores there is anything to look at on.
    needs: u64,
    due: [Due; CORES],
    step: Option<Step>,
    /// No step before then.
    next: u64,
}

/// How many calls of the kernel one step of a look makes: the uses of
/// 16 times and as many slices.
const LOOK_CALLS: u32 = 32;

/// The scheduler.
pub struct Scheduler<'a, G: Gate> {
    k: Kernel<'a, G>,
    own: Own<'a>,
    rows: &'a mut [Row],
    front: Front,
    shares: Shares<'a>,
    watch: Watch,
    /// How many slices the kernel did not take since the start.
    untold: u64,
}

impl<'a, G: Gate> Scheduler<'a, G> {
    /// With a row for each time there can be, all [`Row::EMPTY`], and
    /// as many for the askers, all [`Share::EMPTY`].
    #[must_use]
    pub fn over(
        k: Kernel<'a, G>,
        own: Own<'a>,
        rows: &'a mut [Row],
        shares: &'a mut [Share],
    ) -> Scheduler<'a, G> {
        let front = Front {
            wish: 0,
            up: 0,
            from: Some(0),
            unsure: false,
        };
        Scheduler {
            k,
            own,
            rows,
            front,
            shares: Shares::over(shares, own.bounds.keep),
            watch: Watch {
                needs: 0,
                due: [Due { at: 0, wait: 0 }; CORES],
                step: None,
                next: 0,
            },
            untold: 0,
        }
    }

    /// Do what is asked, and say what to answer.
    pub fn handle(&mut self, request: &Request) -> Answer {
        let now = (self.own.now)();
        for row in self.rows.iter_mut() {
            if row.stage == Stage::Resting && row.until <= now {
                *row = Row::EMPTY;
            }
        }
        self.turn();
        // Whoever asks without a pause pays for the looks it holds up.
        let long_ago = now.saturating_sub(self.own.bounds.look);
        if self.next_look() <= long_ago {
            self.watch();
        }
        let asker = match request.badge {
            0 => Some(Asker::WHOLE),
            badge => Asker::from_badge(badge),
        };
        let done = match asker {
            None => Err(Why::Refused),
            Some(asker) => self.done(asker, request, now),
        };
        match done {
            Ok(answer) => answer,
            Err(Why::Refused) => Answer::new(REFUSED, &[]),
            Err(Why::Limit) => Answer::new(LIMIT, &[]),
            Err(Why::Failed(e)) => Answer::new(FAILED, &[e.word()]),
        }
    }

    /// Serve for ever. Back only with an error that stays.
    pub fn serve(&mut self) -> Error {
        let mut answer: Option<Answer> = None;
        let mut failed = 0u32;
        loop {
            match self.next(answer.take()) {
                Ok(request) => {
                    failed = 0;
                    answer = request.map(|request| self.handle(&request));
                }
                // Nobody asked, and there is a change of front to end or
                // a look to take. It runs on its reserve.
                Err(Error::Kernel(Status::TimedOut)) => {
                    self.turn();
                    self.watch();
                }
                Err(e) => {
                    failed = failed.saturating_add(1);
                    if failed >= SERVE_TRIES {
                        return e;
                    }
                    // As the memory manager: refused for want of time,
                    // it runs again only with its reserve filled.
                    if e != Error::Kernel(Status::NotConfigured) {
                        ipc::yield_now(&self.k);
                    }
                }
            }
        }
    }

    /// Give the last answer and wait for the next request; nothing
    /// for what is none.
    fn next(&mut self, answer: Option<Answer>) -> Result<Option<Request>, Error> {
        let k = self.k;
        let until = self.until();
        let Own {
            endpoint, reply, ..
        } = self.own;
        // Nobody has a capability to send it.
        let nothing = Taking::new(0, false, false, 0).ok_or(Error::NoSlot)?;
        k.buffer.ok_or(Error::NoBuffer)?.take_into(&[], nothing)?;
        let served = match answer {
            None => ipc::recv(&k, endpoint, reply, until),
            Some(answer) => {
                // A copy that can be bound and lent. Whether it was
                // taken is not asked: an asker that did not get it ends
                // the time.
                let rights = Rights::READ.union(Rights::WRITE);
                let gift = answer.gift.map(|slot| [(slot, Transfer::Copy(rights))]);
                let message = Message {
                    label: answer.label,
                    words: answer.words(),
                    caps: gift.as_ref().map_or(&[], |g| g.as_slice()),
                };
                ipc::reply_recv(&k, reply, endpoint, &message, until)?
            }
        };
        match served.heard? {
            Heard::Message(message) => Ok(Some(request(&message))),
            // Its endpoint is nobody's for faults and its thread
            // listens to no notification.
            Heard::Fault(_) | Heard::Notified(_) => Ok(None),
        }
    }

    fn done(&mut self, asker: Asker, request: &Request, now: u64) -> Result<Answer, Why> {
        let badge = asker.badge();
        let [first, second, third, fourth, fifth, _] = request.words;
        match (request.label, request.count) {
            (ASK, 5) => {
                let class = Class::from_raw(second).ok_or(Why::Refused)?;
                self.ask(asker, first, class, (third, fourth), fifth, now)
            }
            (CHANGE, 3) => {
                let n = self.find(badge, first).ok_or(Why::Refused)?;
                self.change(asker, n, (second, third), now)
            }
            (END, 1) => {
                let n = self.find(badge, first).ok_or(Why::Refused)?;
                let left = self.end(n)?;
                Ok(Answer::new(DONE, &[left]))
            }
            (STATE, 1) => self.state(asker, first, now),
            (FRONT, 1) => self.choose_front(asker, first),
            (LEAVE, 1) if asker.whole => {
                let badge = match first {
                    0 => badge,
                    first => Asker::from_badge(first).ok_or(Why::Refused)?.badge(),
                };
                self.leave(|row| row.badge == badge)
            }
            (LEAVE, 2) if asker.whole && first != 0 && first <= second => {
                self.leave(|row| (first..=second).contains(&(row.badge >> NUMBER_AT)))
            }
            _ => Err(Why::Refused),
        }
    }

    /// One step of the end of all times whose row says that it is of
    /// those: how much is left at least. Those that failed to end come
    /// last, so that one does not keep the others.
    fn leave(&mut self, of: impl Fn(&Row) -> bool) -> Result<Answer, Why> {
        let at = |stage| {
            let its = |row: &Row| row.stage == stage && of(row);
            (
                self.rows.iter().position(its),
                self.rows.iter().filter(|row| its(row)).count(),
            )
        };
        let ((live, more), (ending, rest)) = (at(Stage::Live), at(Stage::Ending));
        let Some(n) = live.or(ending) else {
            return Ok(Answer::new(DONE, &[0]));
        };
        let left = self.end(n)?;
        let others = more.saturating_add(rest).saturating_sub(1);
        let others = u64::try_from(others).unwrap_or(u64::MAX);
        Ok(Answer::new(DONE, &[others.saturating_add(left)]))
    }

    fn find(&self, badge: u64, name: u64) -> Option<usize> {
        self.rows.iter().position(|row| row.is(badge, name))
    }

    /// The context of row `n`: its slot in the root CNode.
    fn slot(&self, n: usize) -> Result<u32, Error> {
        let n = u32::try_from(n).map_err(|_| Error::NoSlot)?;
        self.own.first.checked_add(n).ok_or(Error::NoSlot)
    }

    /// The parts of `core` taken for deadlines, and those of them that
    /// are the asker's; without those of row `but`.
    fn taken(&self, core: u32, badge: u64, but: Option<usize>, now: u64) -> (u32, u32) {
        let mut taken = (0u32, 0u32);
        for (n, row) in self.rows.iter().enumerate() {
            if row.stage == Stage::Free || row.core != core || Some(n) == but {
                continue;
            }
            let parts = row.taken(now);
            taken.0 = taken.0.saturating_add(parts);
            if row.badge == badge {
                taken.1 = taken.1.saturating_add(parts);
            }
        }
        taken
    }

    /// The most parts of `core` that go to deadlines, or none if there
    /// is no such core or it has nothing to give: it does not run.
    fn most(&self, core: u32) -> Option<u32> {
        let n = usize::try_from(core).ok()?;
        let spoken = *self.own.spoken.get(n)?;
        if spoken >= WHOLE {
            return None;
        }
        let front = self.own.front.get(n).copied().unwrap_or(0);
        Some(MOST_DEADLINE.saturating_sub(spoken.saturating_add(front)))
    }

    /// Whether `core` has room for a time in front.
    fn has_front(&self, core: u32) -> bool {
        let n = usize::try_from(core).unwrap_or(usize::MAX);
        let (budget, period) = self.own.bounds.front;
        let set_aside = self.own.front.get(n).copied().unwrap_or(0);
        self.most(core).is_some() && set_aside >= parts(budget, period)
    }

    /// Whether this asker has a time in front on `core`, or had one
    /// within its last period.
    fn is_in_front_on(&self, core: u32, badge: u64) -> bool {
        self.rows
            .iter()
            .any(|row| is_of(row, badge) && (row.core, row.class) == (core, Class::Front))
    }

    /// Whether `more` parts of `core` are there for the asker, with
    /// what row `but` has given back: how many are free after it.
    fn room(
        &self,
        asker: Asker,
        core: u32,
        more: u32,
        but: Option<usize>,
        now: u64,
    ) -> Option<u32> {
        let (all, own) = self.taken(core, asker.badge(), but, now);
        if own.saturating_add(more) > u32::from(asker.parts) {
            return None;
        }
        self.most(core)?.checked_sub(all.saturating_add(more))
    }

    /// Whether a deadline that has `load` on `core`, and counts as
    /// `heavy` for the others there, is kept, and whether theirs still
    /// are. It is that of row `but`, or a new one.
    fn fits(
        &self,
        core: u32,
        (load, heavy): (Load, Load),
        but: Option<usize>,
        now: u64,
        steps: &mut u32,
    ) -> bool {
        let there = |(n, row): &(usize, &Row)| {
            row.stage != Stage::Free
                && row.class == Class::Deadline
                && row.core == core
                && Some(*n) != but
        };
        let others = self.rows.iter().enumerate().filter(there);
        if others.clone().count() >= MOST_ON_CORE {
            return false;
        }
        let late = self.own.bounds.late;
        let loads = others.clone().map(|(_, row)| row.load(now));
        if !is_kept(load, loads, late, steps) {
            return false;
        }
        // Nothing was promised to one that ends, and those above are not
        // kept waiting.
        let below =
            |(_, row): &(usize, &Row)| row.stage == Stage::Live && row.load.level <= heavy.level;
        others.clone().filter(below).all(|(n, row)| {
            let rest = others.clone().filter(|(m, _)| *m != n);
            let loads = rest.map(|(_, row)| row.load(now));
            is_kept(row.load, loads.chain([heavy]), late, steps)
        })
    }

    /// The core for a deadline that can be on any: the one with the
    /// most room, if it is kept there, or one of the next.
    fn choose_for(&self, asker: Asker, load: Load, more: u32, now: u64) -> Option<u32> {
        let cores = u32::try_from(self.own.spoken.len()).unwrap_or(u32::MAX);
        let mut steps = PROMISE_STEPS;
        let mut tried = 0u64;
        for _ in 0..TRIES {
            let bit = |core: u32| 1u64.checked_shl(core).unwrap_or(0);
            let rooms = (0..cores)
                .filter(|core| tried & bit(*core) == 0)
                .filter_map(|core| Some((self.room(asker, core, more, None, now)?, core)));
            // The first of those with as much.
            let (_, core) = rooms.min_by_key(|(room, _)| WHOLE.saturating_sub(*room))?;
            if self.fits(core, (load, load), None, now, &mut steps) {
                return Some(core);
            }
            tried |= bit(core);
        }
        None
    }

    /// The core for a reserve that can be on any: the one with the most
    /// room. It is promised its parts of the core, and nothing of when.
    fn choose_reserve(&self, asker: Asker, more: u32, now: u64) -> Option<u32> {
        let cores = u32::try_from(self.own.spoken.len()).unwrap_or(u32::MAX);
        let rooms =
            (0..cores).filter_map(|core| Some((self.room(asker, core, more, None, now)?, core)));
        rooms
            .min_by_key(|(room, _)| WHOLE.saturating_sub(*room))
            .map(|(_, core)| core)
    }

    /// The core for another time that can be on any: the one with the
    /// fewest of its class. The front is of the shared one there.
    fn choose(&self, class: Class, badge: u64) -> Option<u32> {
        let as_one = |class| match class {
            Class::Front => Class::Shared,
            class => class,
        };
        let cores = u32::try_from(self.own.spoken.len()).unwrap_or(u32::MAX);
        let here = |core| {
            let same = |row: &&Row| {
                let out = matches!(row.stage, Stage::Live | Stage::Ending);
                out && (row.core, as_one(row.class)) == (core, as_one(class))
            };
            self.rows.iter().filter(same).count()
        };
        let there = (0..cores).filter(|core| match class {
            Class::Front => self.has_front(*core) && !self.is_in_front_on(*core, badge),
            _ => self.most(*core).is_some(),
        });
        there.min_by_key(|core| here(*core))
    }

    fn ask(
        &mut self,
        asker: Asker,
        name: u64,
        class: Class,
        (budget, period): (u64, u64),
        core: u64,
        now: u64,
    ) -> Result<Answer, Why> {
        let badge = asker.badge();
        if !asker.may(class)
            || !self.own.bounds.hold(class, budget, period)
            || self.find(badge, name).is_some()
        {
            return Err(Why::Refused);
        }
        let load = self.own.bounds.load(class, (budget, period));
        let load = load.ok_or(Why::Refused)?;
        let has = self.rows.iter().filter(|row| is_of(row, badge)).count();
        let needs = if class == Class::Front { 2 } else { 1 };
        if has.saturating_add(needs) > usize::from(asker.most) {
            return Err(Why::Limit);
        }
        let more = self.own.bounds.parts_of(class, (budget, period));
        let more = more.ok_or(Why::Refused)?;
        let core = if core == ANY {
            let found = match class {
                Class::Deadline => self.choose_for(asker, load, more, now),
                Class::Reserve => self.choose_reserve(asker, more, now),
                Class::Shared | Class::Background | Class::Front => self.choose(class, badge),
            };
            found.ok_or(Why::Limit)?
        } else {
            let core = u32::try_from(core).map_err(|_| Why::Refused)?;
            self.most(core).ok_or(Why::Refused)?;
            if class == Class::Front {
                if !self.has_front(core) {
                    return Err(Why::Refused);
                }
                if self.is_in_front_on(core, badge) {
                    return Err(Why::Limit);
                }
            }
            if matches!(class, Class::Deadline | Class::Reserve) {
                self.room(asker, core, more, None, now).ok_or(Why::Limit)?;
            }
            if class == Class::Deadline {
                let mut steps = PROMISE_STEPS;
                if !self.fits(core, (load, load), None, now, &mut steps) {
                    return Err(Why::Limit);
                }
            }
            core
        };
        let free = |(_, row): &(usize, &Row)| row.stage == Stage::Free;
        let mut free = self.rows.iter().enumerate().filter(free).map(|(n, _)| n);
        let n = free.next().ok_or(Why::Limit)?;
        let second = match class {
            Class::Front => Some(free.next().ok_or(Why::Limit)?),
            _ => None,
        };
        let asked = load.budget;
        let mut load = load;
        if matches!(class, Class::Shared | Class::Front) {
            let number = self.shares.given(badge, core).unwrap_or(ONE);
            load = self.cut(load, number);
            self.watch_core(core, now);
        }
        // In the books before it is out.
        let row = Row {
            stage: Stage::Live,
            badge,
            name,
            class,
            core,
            parts: more,
            load,
            other: second,
            asked: if class == Class::Shared { asked } else { 0 },
            ..Row::EMPTY
        };
        *self.row(n)? = row;
        if let Some(second) = second {
            *self.row(second)? = Row {
                stage: Stage::Second,
                other: Some(n),
                asked,
                ..row
            };
            self.tell_number(n, asker)?;
            self.tell_number(second, asker)?;
            self.settle(second);
            self.give_front(n, second, load)?;
        } else {
            self.tell_number(n, asker)?;
            if class == Class::Shared {
                self.settle(n);
            }
            self.give(n, load, load.level)?;
        }
        let promise = u64::from(class == Class::Deadline);
        let mut answer = Answer::new(DONE, &[u64::from(core), promise]);
        answer.gift = Some(SlotAddr::root(self.slot(n)?));
        Ok(answer)
    }

    /// Give both contexts of a time in front what they have, and say
    /// that they belong together.
    fn give_front(&mut self, n: usize, second: usize, load: Load) -> Result<(), Error> {
        let (budget, period) = self.own.bounds.front;
        let row = *self.row(n)?;
        let level = self.level_of(&row);
        let first = Load {
            budget,
            period,
            level,
        };
        self.row(n)?.load = first;
        self.give(second, load, load.level)?;
        self.give(n, first, first.level)?;
        let told = self.pair(n, second);
        if told.is_err() {
            self.broke(n);
        }
        told
    }

    /// Tell the kernel that the thread of row `n` goes on on the context
    /// of row `second`. It ends that by itself when the first is
    /// unbound, when either has no budget and when either goes, and
    /// when the first is given words while nobody has it: so this comes
    /// last.
    fn pair(&self, n: usize, second: usize) -> Result<(), Error> {
        let of = |n| Ok::<_, Error>(Cap::<Sched>::at(SlotAddr::root(self.slot(n)?)));
        let (first, second) = (of(n)?, of(second)?);
        let (k, control) = (self.k, self.own.control);
        again(
            BUSY_TRIES,
            || control.set_second(&k, first, Some(second)),
            || ipc::yield_now(&k),
        )
    }

    /// Whether the context of row `second` is what the thread of
    /// another goes on on. Nobody but this server makes pairs, so that
    /// other is the first it was given with.
    fn is_paired(&self, second: usize) -> Result<bool, Error> {
        let of: Cap<Sched> = Cap::at(SlotAddr::root(self.slot(second)?));
        let k = self.k;
        let has = again(BUSY_TRIES, || of.consumed(&k), || ipc::yield_now(&k))?;
        Ok(has.pair == Some(Place::Second))
    }

    /// Say who is in front: a badge, or nought. The answer is whether
    /// it is so by now.
    fn choose_front(&mut self, asker: Asker, badge: u64) -> Result<Answer, Why> {
        let may = |asker: Asker| asker.may(Class::Front);
        if !asker.chooses || (badge != 0 && !Asker::from_badge(badge).is_some_and(may)) {
            return Err(Why::Refused);
        }
        self.front.wish = badge;
        self.turn();
        let now = self.front.up == badge && !self.front.unsure;
        Ok(Answer::new(DONE, &[u64::from(now)]))
    }

    /// The level of the first context of a time in front.
    fn level_of(&self, row: &Row) -> u8 {
        if row.stage == Stage::Live && row.badge == self.front.up {
            levels::FRONT
        } else {
            levels::SHARED
        }
    }

    /// Go on with a change of front, as far as it can be now. Whoever
    /// was in front is down first, and the next is up a period later:
    /// the one before may have used its budget in this one.
    fn turn(&mut self) {
        if self.front.up != self.front.wish && self.front.up != 0 {
            self.front.up = 0;
            self.front.from = None;
            self.front.unsure = true;
        }
        self.put_levels();
        if self.front.unsure {
            return;
        }
        let now = (self.own.now)();
        let after = now.saturating_add(self.own.bounds.front.1);
        let from = *self.front.from.get_or_insert(after);
        if self.front.up != self.front.wish && from <= now {
            self.front.up = self.front.wish;
            self.front.unsure = true;
            self.put_levels();
        }
    }

    /// Tell the kernel each level that is not as it should be, up to
    /// [`MOST_LEVELS`]. One that fails and what is left come at the next
    /// turn.
    fn put_levels(&mut self) {
        if !self.front.unsure {
            return;
        }
        let (mut all, mut told) = (true, 0u32);
        for n in 0..self.rows.len() {
            let Some(row) = self.rows.get(n).copied() else {
                break;
            };
            let out = matches!(row.stage, Stage::Live | Stage::Ending);
            let level = self.level_of(&row);
            if !out || row.class != Class::Front || row.load.level == level {
                continue;
            }
            if told >= MOST_LEVELS {
                all = false;
                break;
            }
            told = told.saturating_add(1);
            if self.set_level(n, level).is_ok() {
                if let Some(row) = self.rows.get_mut(n) {
                    row.load.level = level;
                }
            } else {
                all = false;
            }
        }
        self.front.unsure = !all;
    }

    /// What a time is told that asked for `load` and is one of `number`
    /// ready together.
    fn cut(&self, load: Load, number: u32) -> Load {
        let slice = slice(load.budget, number, self.own.bounds.split);
        Load {
            budget: slice,
            period: slice,
            ..load
        }
    }

    /// Whether row `n` can be told a slice: see [`Row::asked`].
    fn is_shared(&self, n: usize) -> bool {
        self.rows.get(n).is_some_and(|row| row.asked != 0)
    }

    /// Write down the turns that row `n` had since it was last asked,
    /// each by the slice it has had since. If the kernel does not say,
    /// it is not known, and counting begins anew.
    fn settle(&mut self, n: usize) {
        let k = self.k;
        let ran = self.slot(n).and_then(|slot| {
            let of: Cap<Sched> = Cap::at(SlotAddr::root(slot));
            again(BUSY_TRIES, || of.consumed(&k), || ipc::yield_now(&k))
        });
        let ran = ran.ok().map(|has| has.ran);
        let Some(row) = self.rows.get_mut(n) else {
            return;
        };
        if let (Some(was), Some(ran)) = (row.ran, ran) {
            let more = turns(ran.saturating_sub(was), row.load.budget);
            row.turns = row.turns.saturating_add(more);
            self.shares.had(row.badge, row.core, more, row.turns);
        }
        row.ran = ran;
    }

    /// Somebody has a time more or less on `core`: whether it is to be
    /// looked at, and from when.
    fn watch_core(&mut self, core: u32, now: u64) {
        let bit = 1u64.checked_shl(core).unwrap_or(0);
        if !self.shares.needs(core) {
            self.watch.needs &= !bit;
            return;
        }
        if self.watch.needs & bit != 0 {
            return;
        }
        self.watch.needs |= bit;
        let wait = self.own.bounds.look;
        let n = usize::try_from(core).unwrap_or(usize::MAX);
        if let Some(due) = self.watch.due.get_mut(n) {
            *due = Due {
                at: now.saturating_add(wait),
                wait,
            };
        }
    }

    /// The core to look at first, and from when.
    fn due(&self) -> Option<(u64, u32)> {
        let needs = |core: u32| self.watch.needs & 1u64.checked_shl(core).unwrap_or(0) != 0;
        let due = (0u32..).zip(self.watch.due.iter());
        due.filter(|(core, _)| needs(*core))
            .map(|(core, due)| (due.at, core))
            .min()
    }

    /// When the next step of a look is due.
    fn next_look(&self) -> u64 {
        let at = match self.watch.step {
            Some(_) => 0,
            None => self.due().map_or(FOREVER, |(at, _)| at),
        };
        at.max(self.watch.next)
    }

    /// The next step of a look, if it is time: read what the times that
    /// share a core ran, work out how many of each asker's are ready
    /// together, and tell the kernel the slices that follow. It makes
    /// [`LOOK_CALLS`] calls at most, and none in a period with a change
    /// of front: its reserve is to hold the longer of the two and not
    /// both.
    fn watch(&mut self) {
        let now = (self.own.now)();
        if now < self.next_look() || self.front.unsure || self.front.up != self.front.wish {
            return;
        }
        let begin = || self.due().map(|(_, core)| Step::Read(core, 0));
        let Some(mut step) = self.watch.step.or_else(begin) else {
            return;
        };
        self.watch.next = now.saturating_add(self.own.bounds.between);
        let mut calls = 0u32;
        loop {
            let (core, n) = match step {
                Step::Read(core, n) | Step::Tell(core, n) => (core, n),
            };
            let Some(row) = self.rows.get(n).copied() else {
                if matches!(step, Step::Read(..)) {
                    self.count(core, now);
                    step = Step::Tell(core, 0);
                    continue;
                }
                self.watch.step = None;
                return;
            };
            let next = n.saturating_add(1);
            let tells = matches!(step, Step::Tell(..));
            let told = self.cut(
                Load {
                    budget: row.asked,
                    ..row.load
                },
                self.shares.number(row.badge, core),
            );
            // An eighth is not worth a call.
            let far = told.budget.abs_diff(row.load.budget).saturating_mul(8) > row.load.budget;
            if row.core == core && self.is_shared(n) && (!tells || far || row.unsure) {
                if calls >= LOOK_CALLS {
                    self.watch.step = Some(step);
                    return;
                }
                calls = calls.saturating_add(1);
                if tells {
                    self.tell_slice(n, told);
                } else {
                    self.settle(n);
                }
            }
            step = if tells {
                Step::Tell(core, next)
            } else {
                Step::Read(core, next)
            };
        }
    }

    /// All uses of `core` are read: the numbers anew, and when the next
    /// look is.
    fn count(&mut self, core: u32, now: u64) {
        let ran = self.shares.close(core, now);
        for row in self.rows.iter_mut().filter(|row| row.core == core) {
            row.turns = 0;
        }
        let bounds = self.own.bounds;
        let n = usize::try_from(core).unwrap_or(usize::MAX);
        if let Some(due) = self.watch.due.get_mut(n) {
            due.wait = if ran {
                bounds.look
            } else {
                due.wait.saturating_mul(2).min(bounds.keep)
            };
            due.at = now.saturating_add(due.wait);
        }
        if !self.shares.needs(core) {
            self.watch.needs &= !1u64.checked_shl(core).unwrap_or(0);
        }
    }

    /// Another slice for row `n`, which has one. If the kernel does not
    /// take it, whichever it has is a slice, so nothing is broken by it;
    /// it is told again at the next look.
    fn tell_slice(&mut self, n: usize, told: Load) {
        // Since it was read a moment ago it can have run a little more
        // with the old one: that is counted by the new.
        let (k, control) = (self.k, self.own.control);
        let Some(core) = self.rows.get(n).map(|row| row.core) else {
            return;
        };
        let done = self.slot(n).and_then(|slot| {
            let of: Cap<Sched> = Cap::at(SlotAddr::root(slot));
            again(
                BUSY_TRIES,
                || control.configure(&k, of, told.budget, told.period, core),
                || ipc::yield_now(&k),
            )
        });
        if done.is_err() {
            self.untold = self.untold.saturating_add(1);
        }
        if let Some(row) = self.rows.get_mut(n) {
            row.unsure = done.is_err();
            if done.is_ok() {
                row.load = told;
            }
        }
    }

    /// Until when it can wait for the next request.
    fn until(&self) -> u64 {
        let Front {
            wish,
            up,
            from,
            unsure,
        } = self.front;
        if wish == up && !unsure {
            return self.next_look();
        }
        let later = (self.own.now)().saturating_add(self.own.bounds.front.1);
        if unsure {
            later
        } else {
            from.unwrap_or(later)
        }
    }

    fn change(
        &mut self,
        asker: Asker,
        n: usize,
        (budget, period): (u64, u64),
        now: u64,
    ) -> Result<Answer, Why> {
        let bounds = self.own.bounds;
        let row = *self.row(n)?;
        // Whoever has a reserve ends it and asks for another.
        let changes = row.stage == Stage::Live && row.class != Class::Reserve;
        if !changes || !bounds.hold(row.class, budget, period) {
            return Err(Why::Refused);
        }
        let load = bounds.load(row.class, (budget, period));
        let load = load.ok_or(Why::Refused)?;
        let promise = row.class == Class::Deadline;
        let old_until = if row.changed(now) { row.until } else { 0 };
        if promise {
            // What it has had, back to the first change that still
            // counts, and what it is to have.
            let old = row.load(now);
            let more = parts(load.budget, load.period);
            // What it has had there is room for.
            self.room(asker, row.core, more, Some(n), now)
                .ok_or(Why::Limit)?;
            let mut steps = PROMISE_STEPS;
            if !self.fits(row.core, (load, load.or(old)), Some(n), now, &mut steps) {
                return Err(Why::Limit);
            }
            let old_period = if row.changed(now) { row.old_period } else { 0 };
            // Both count, from before the kernel is told.
            *self.row(n)? = Row {
                parts: more,
                load,
                old_parts: row.taken(now),
                old_load: old,
                old_period: old_period.max(row.load.period),
                until: u64::MAX,
                ..row
            };
        }
        // Of a time in front, what its thread goes on with. The small
        // budget is always the same.
        let of = row.other.unwrap_or(n);
        let was = self.row(of)?.load.level;
        let was = if of == n { row.load.level } else { was };
        if matches!(row.class, Class::Shared | Class::Front) {
            // What it ran so far was with the slice it had.
            self.settle(of);
            let told = self.cut(load, self.shares.number(row.badge, row.core));
            self.give(of, told, was)?;
            let row = self.row(of)?;
            (row.load, row.asked, row.unsure) = (told, load.budget, false);
        } else {
            self.give(of, load, was)?;
        }
        if let Some(second) = row.other {
            // Whoever has the first can take it from its thread, which
            // ends the pair. This makes it again.
            let paired = match self.is_paired(second) {
                Ok(false) => self.pair(n, second),
                other => other.map(|_| ()),
            };
            if let Err(e) = paired {
                self.broke(n);
                return Err(e.into());
            }
        }
        let after = (self.own.now)().saturating_add(row.load.period);
        if promise {
            self.row(n)?.until = after.max(old_until);
        }
        Ok(Answer::new(DONE, &[u64::from(promise)]))
    }

    /// Take back what row `n` has out: how much is left at least.
    fn end(&mut self, n: usize) -> Result<u64, Why> {
        let second = self.row(n)?.other;
        let of = second.unwrap_or(n);
        if self.is_shared(of) {
            // What it ran is its asker's also when it is gone.
            self.settle(of);
        }
        self.row(n)?.stage = Stage::Ending;
        self.row(of)?.asked = 0;
        // First the time: a thread that runs on it stops now. With that
        // the kernel forgets that the two belong together.
        self.configure(n, 0, 0)?;
        if let Some(second) = second {
            self.configure(second, 0, 0)?;
            if !self.take_back(second)? {
                return Ok(1);
            }
        }
        if !self.take_back(n)? {
            return Ok(1);
        }
        let now = (self.own.now)();
        let Row {
            badge, core, class, ..
        } = *self.row(n)?;
        if matches!(class, Class::Shared | Class::Front) {
            self.shares.gone(badge, core, now);
            self.watch_core(core, now);
        }
        if let Some(second) = second {
            *self.row(second)? = Row::EMPTY;
            // Else its asker could have another whole small budget by
            // ending this one.
            let row = self.row(n)?;
            row.other = None;
            row.until = now.saturating_add(row.load.period);
            row.stage = Stage::Resting;
            return Ok(0);
        }
        let row = self.row(n)?;
        if matches!(row.class, Class::Deadline | Class::Reserve) {
            // From here on it is nobody's, and still taken.
            let old = if row.changed(now) { row.old_period } else { 0 };
            row.parts = row.taken(now);
            let until = now.saturating_add(row.load.period.max(old));
            row.load = row.load(now);
            row.until = until;
            row.old_parts = 0;
            row.old_load = NOTHING;
            row.stage = Stage::Resting;
        } else {
            *row = Row::EMPTY;
        }
        Ok(0)
    }

    /// Take the context of row `n` from everybody. Whether it is
    /// nobody's now: else something is left to do.
    fn take_back(&self, n: usize) -> Result<bool, Error> {
        let slot = self.slot(n)?;
        let (k, root) = (self.k, self.own.root);
        let revoked = again(REVOKE_TRIES, || root.revoke(&k, slot), || {});
        match revoked {
            Ok(()) => {}
            Err(Error::Spent(_)) => return Ok(false),
            Err(e) => return Err(e),
        }
        // No copy is left to bind it with again. The thread it was
        // bound to may still be there.
        let context: Cap<Sched> = Cap::at(SlotAddr::root(slot));
        for _ in 0..UNBIND_TRIES {
            match again(BUSY_TRIES, || context.unbind(&k), || ipc::yield_now(&k)) {
                Ok(()) => {}
                Err(Error::Kernel(Status::NotMapped)) => return Ok(true),
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    fn state(&self, asker: Asker, core: u64, now: u64) -> Result<Answer, Why> {
        let core = u32::try_from(core).map_err(|_| Why::Refused)?;
        let most = self.most(core).ok_or(Why::Refused)?;
        let badge = asker.badge();
        let (all, own) = self.taken(core, badge, None, now);
        let has = self.rows.iter().filter(|row| is_of(row, badge)).count();
        let free = self.rows.iter().filter(|row| row.stage == Stage::Free);
        let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        Ok(Answer::new(
            DONE,
            &[
                u64::from(own),
                u64::from(most.saturating_sub(all)),
                count(has),
                count(free.count()),
                count(self.own.spoken.len()),
                self.untold,
            ],
        ))
    }

    fn row(&mut self, n: usize) -> Result<&mut Row, Error> {
        self.rows.get_mut(n).ok_or(Error::NoSlot)
    }

    /// Tell the kernel what the context of row `n` has, and its level.
    /// Its thread can be given none higher. If one of them fails, it
    /// can only be ended.
    ///
    /// The level it had, `was`, says which of the two is first: one
    /// that goes down, before the words, and one that goes up, after
    /// them. So what stands in between is at no moment more to anybody
    /// than what it had or than what it is to have. (One that is
    /// nobody's yet has no thread, and either will do.)
    fn give(&mut self, n: usize, load: Load, was: u8) -> Result<(), Error> {
        // Such a one could lose every other period.
        if load.budget < self.own.bounds.least {
            self.broke(n);
            return Err(Error::Kernel(Status::BadArgument));
        }
        if load.level < was {
            self.tell_level(n, load.level)?;
            return self.configure(n, load.budget, load.period);
        }
        self.configure(n, load.budget, load.period)?;
        self.tell_level(n, load.level)
    }

    /// Tell the kernel for whom a thread works on the context of row `n`:
    /// that is what it says of a server that stops at such work. A reserve
    /// is nobody's work.
    fn tell_number(&mut self, n: usize, asker: Asker) -> Result<(), Error> {
        let context: Cap<Sched> = Cap::at(SlotAddr::root(self.slot(n)?));
        let (k, control) = (self.k, self.own.control);
        let told = again(
            BUSY_TRIES,
            || control.set_number(&k, context, asker.number),
            || ipc::yield_now(&k),
        );
        if told.is_err() {
            self.broke(n);
        }
        told
    }

    /// As [`Self::set_level`]; if it fails, the time can only be ended.
    fn tell_level(&mut self, n: usize, level: u8) -> Result<(), Error> {
        let told = self.set_level(n, level);
        if told.is_err() {
            self.broke(n);
        }
        told
    }

    /// Tell the kernel the level of the context of row `n`, which is
    /// the most its thread can have as well.
    fn set_level(&self, n: usize, level: u8) -> Result<(), Error> {
        let context: Cap<Sched> = Cap::at(SlotAddr::root(self.slot(n)?));
        let (k, control) = (self.k, self.own.control);
        again(
            BUSY_TRIES,
            || control.set_priority(&k, context, level, level),
            || ipc::yield_now(&k),
        )
    }

    /// The kernel was not told all of row `n`: its time can only be
    /// ended. That is said in the row its asker names.
    fn broke(&mut self, n: usize) {
        let named = match self.rows.get(n) {
            Some(row) if row.stage == Stage::Second => row.other.unwrap_or(n),
            _ => n,
        };
        let mut second = None;
        if let Some(row) = self.rows.get_mut(named) {
            row.stage = Stage::Ending;
            row.asked = 0;
            second = row.other;
        }
        if let Some(row) = second.and_then(|second| self.rows.get_mut(second)) {
            row.asked = 0;
        }
    }

    /// Tell the kernel what time the context of row `n` has. If that fails,
    /// which of the two it has is not known, and it can only be ended.
    fn configure(&mut self, n: usize, budget: u64, period: u64) -> Result<(), Error> {
        let context: Cap<Sched> = Cap::at(SlotAddr::root(self.slot(n)?));
        let (k, control) = (self.k, self.own.control);
        let core = self.row(n)?.core;
        let told = again(
            BUSY_TRIES,
            || control.configure(&k, context, budget, period, core),
            || ipc::yield_now(&k),
        );
        if told.is_err() {
            self.broke(n);
        }
        told
    }
}

/// How often the server's own receive may fail, one time after the
/// other, before that is its end.
const SERVE_TRIES: u32 = 10_000;

/// The request a message is. All words of a call to the scheduler are
/// in registers: with more it is none.
fn request(message: &Incoming) -> Request {
    let mut words = [0; WORDS];
    for (to, from) in words.iter_mut().zip(message.first) {
        *to = from;
    }
    Request {
        badge: message.badge,
        label: message.label,
        count: usize::from(message.words),
        words,
    }
}

/// Whether the row counts as one of this asker's times. One that rests
/// does: else an asker could fill the books with those.
fn is_of(row: &Row, badge: u64) -> bool {
    row.stage != Stage::Free && row.badge == badge
}
